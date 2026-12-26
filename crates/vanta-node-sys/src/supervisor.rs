use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::{Child, Command};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use vanta_proto::{ErrorCode, VantaError};
use vanta_telemetry::{Category, Event, TelemetrySession};

const DEFAULT_INITIAL_BACKOFF_MS: u64 = 100;
const DEFAULT_MAX_BACKOFF_MS: u64 = 5_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestartPolicy {
    Never,
    OnFailure,
    Always,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildSpec {
    pub name: String,
    pub program: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub restart_policy: RestartPolicy,
    pub stop_timeout_ms: u64,
}

impl ChildSpec {
    pub fn new(name: impl Into<String>, program: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            program: program.into(),
            args: Vec::new(),
            env: BTreeMap::new(),
            restart_policy: RestartPolicy::OnFailure,
            stop_timeout_ms: 2_000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessState {
    Starting,
    Running,
    Backoff,
    Stopped,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessStatus {
    pub name: String,
    pub state: ProcessState,
    pub pid: Option<u32>,
    pub restarts: u64,
    pub last_exit_code: Option<i32>,
    pub last_error: Option<String>,
}

struct SupervisedEntry {
    status: Arc<Mutex<ProcessStatus>>,
    shutdown_tx: watch::Sender<bool>,
    join_handle: Option<JoinHandle<()>>,
}

pub struct ProcessSupervisor {
    entries: Mutex<BTreeMap<String, SupervisedEntry>>,
    initial_backoff_ms: u64,
    max_backoff_ms: u64,
    telemetry: Option<Arc<TelemetrySession>>,
}

impl Default for ProcessSupervisor {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessSupervisor {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(BTreeMap::new()),
            initial_backoff_ms: DEFAULT_INITIAL_BACKOFF_MS,
            max_backoff_ms: DEFAULT_MAX_BACKOFF_MS,
            telemetry: None,
        }
    }

    pub fn with_config(
        initial_backoff_ms: u64,
        max_backoff_ms: u64,
        telemetry: Option<Arc<TelemetrySession>>,
    ) -> Self {
        let initial = initial_backoff_ms.max(1);
        let max = max_backoff_ms.max(initial);
        Self {
            entries: Mutex::new(BTreeMap::new()),
            initial_backoff_ms: initial,
            max_backoff_ms: max,
            telemetry,
        }
    }

    pub fn spawn(&self, spec: ChildSpec) -> Result<(), VantaError> {
        if spec.name.trim().is_empty() {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "child process name must not be empty",
            ));
        }
        if spec.program.trim().is_empty() {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "child process program must not be empty",
            ));
        }

        let mut entries = self.entries.lock();
        if let Some(existing) = entries.get(&spec.name) {
            let st = existing.status.lock().state;
            if matches!(
                st,
                ProcessState::Starting | ProcessState::Running | ProcessState::Backoff
            ) {
                return Err(VantaError::new(
                    ErrorCode::AlreadyExists,
                    format!("supervised process '{}' is already active", spec.name),
                ));
            }
        }

        let status = Arc::new(Mutex::new(ProcessStatus {
            name: spec.name.clone(),
            state: ProcessState::Starting,
            pid: None,
            restarts: 0,
            last_exit_code: None,
            last_error: None,
        }));

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let task_status = Arc::clone(&status);
        let telemetry = self.telemetry.clone();
        let initial_backoff_ms = self.initial_backoff_ms;
        let max_backoff_ms = self.max_backoff_ms;
        let name = spec.name.clone();

        let join_handle = tokio::spawn(async move {
            supervise_loop(
                spec,
                task_status,
                shutdown_rx,
                initial_backoff_ms,
                max_backoff_ms,
                telemetry,
            )
            .await;
        });

        entries.insert(
            name,
            SupervisedEntry {
                status,
                shutdown_tx,
                join_handle: Some(join_handle),
            },
        );
        Ok(())
    }

    pub async fn stop(&self, name: &str) -> Result<ProcessStatus, VantaError> {
        let (status, handle) = {
            let mut entries = self.entries.lock();
            let entry = entries.get_mut(name).ok_or_else(|| {
                VantaError::new(
                    ErrorCode::NotFound,
                    format!("supervised process '{name}' not found"),
                )
            })?;
            let _ = entry.shutdown_tx.send(true);
            (Arc::clone(&entry.status), entry.join_handle.take())
        };

        if let Some(handle) = handle {
            let _ = handle.await;
        }

        let snap = status.lock().clone();
        Ok(snap)
    }

    pub async fn shutdown_all(&self) -> Vec<ProcessStatus> {
        type PendingStop = (Arc<Mutex<ProcessStatus>>, Option<JoinHandle<()>>);
        let pending: Vec<PendingStop> = {
            let mut entries = self.entries.lock();
            entries
                .values_mut()
                .map(|entry| {
                    let _ = entry.shutdown_tx.send(true);
                    (Arc::clone(&entry.status), entry.join_handle.take())
                })
                .collect()
        };

        let mut results = Vec::with_capacity(pending.len());
        for (status, handle) in pending {
            if let Some(handle) = handle {
                let _ = handle.await;
            }
            results.push(status.lock().clone());
        }
        results
    }

    pub fn status(&self, name: &str) -> Result<ProcessStatus, VantaError> {
        let entries = self.entries.lock();
        let entry = entries.get(name).ok_or_else(|| {
            VantaError::new(
                ErrorCode::NotFound,
                format!("supervised process '{name}' not found"),
            )
        })?;
        let snap = entry.status.lock().clone();
        Ok(snap)
    }

    pub fn list(&self) -> Vec<ProcessStatus> {
        let entries = self.entries.lock();
        entries.values().map(|e| e.status.lock().clone()).collect()
    }
}

async fn supervise_loop(
    spec: ChildSpec,
    status: Arc<Mutex<ProcessStatus>>,
    mut shutdown_rx: watch::Receiver<bool>,
    initial_backoff_ms: u64,
    max_backoff_ms: u64,
    telemetry: Option<Arc<TelemetrySession>>,
) {
    let mut backoff_ms = initial_backoff_ms;

    loop {
        if *shutdown_rx.borrow() {
            mark_stopped(&status);
            return;
        }

        {
            let mut st = status.lock();
            st.state = ProcessState::Starting;
            st.pid = None;
        }

        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args)
            .envs(&spec.env)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                let msg = format!("failed to spawn '{}': {err}", spec.program);
                {
                    let mut st = status.lock();
                    st.pid = None;
                    st.last_error = Some(msg.clone());
                }
                emit_event(
                    &telemetry,
                    "supervisor.spawn_failed",
                    json!({ "name": spec.name, "error": msg }),
                );
                if matches!(spec.restart_policy, RestartPolicy::Never) {
                    status.lock().state = ProcessState::Failed;
                    return;
                }
                if !wait_backoff(
                    &spec.name,
                    &status,
                    &mut shutdown_rx,
                    &mut backoff_ms,
                    max_backoff_ms,
                )
                .await
                {
                    return;
                }
                continue;
            }
        };

        let pid = child.id();
        {
            let mut st = status.lock();
            st.state = ProcessState::Running;
            st.pid = pid;
            st.last_error = None;
        }
        emit_event(
            &telemetry,
            "supervisor.started",
            json!({ "name": spec.name, "pid": pid }),
        );

        let exit_code: Option<i32>;
        tokio::select! {
            wait_res = child.wait() => {
                match wait_res {
                    Ok(exit_status) => {
                        exit_code = exit_status.code();
                    }
                    Err(err) => {
                        exit_code = None;
                        status.lock().last_error = Some(format!("wait error: {err}"));
                    }
                }
            }
            _ = wait_for_shutdown(&mut shutdown_rx) => {
                graceful_terminate(&mut child, spec.stop_timeout_ms).await;
                mark_stopped(&status);
                emit_event(
                    &telemetry,
                    "supervisor.stopped",
                    json!({ "name": spec.name }),
                );
                return;
            }
        }

        {
            let mut st = status.lock();
            st.pid = None;
            st.last_exit_code = exit_code;
        }
        emit_event(
            &telemetry,
            "supervisor.exited",
            json!({ "name": spec.name, "exit_code": exit_code }),
        );

        let clean_exit = exit_code == Some(0);
        let should_restart = match spec.restart_policy {
            RestartPolicy::Never => false,
            RestartPolicy::OnFailure => !clean_exit,
            RestartPolicy::Always => true,
        };

        if !should_restart {
            status.lock().state = if clean_exit {
                ProcessState::Stopped
            } else {
                ProcessState::Failed
            };
            return;
        }

        if !wait_backoff(
            &spec.name,
            &status,
            &mut shutdown_rx,
            &mut backoff_ms,
            max_backoff_ms,
        )
        .await
        {
            return;
        }
    }
}

async fn wait_backoff(
    _name: &str,
    status: &Arc<Mutex<ProcessStatus>>,
    shutdown_rx: &mut watch::Receiver<bool>,
    backoff_ms: &mut u64,
    max_backoff_ms: u64,
) -> bool {
    {
        let mut st = status.lock();
        st.state = ProcessState::Backoff;
        st.restarts = st.restarts.saturating_add(1);
    }

    let delay = Duration::from_millis(*backoff_ms);
    *backoff_ms = (*backoff_ms).saturating_mul(2).min(max_backoff_ms);

    tokio::select! {
        _ = tokio::time::sleep(delay) => true,
        _ = wait_for_shutdown(shutdown_rx) => {
            mark_stopped(status);
            false
        }
    }
}

async fn wait_for_shutdown(shutdown_rx: &mut watch::Receiver<bool>) {
    while !*shutdown_rx.borrow() {
        if shutdown_rx.changed().await.is_err() {
            return;
        }
    }
}

fn mark_stopped(status: &Arc<Mutex<ProcessStatus>>) {
    let mut st = status.lock();
    st.state = ProcessState::Stopped;
    st.pid = None;
}

async fn graceful_terminate(child: &mut Child, stop_timeout_ms: u64) {
    #[cfg(unix)]
    if let Some(raw_pid) = child.id()
        && let Ok(pid_i32) = i32::try_from(raw_pid)
    {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid_i32),
            nix::sys::signal::Signal::SIGTERM,
        );
    }

    #[cfg(not(unix))]
    {
        let _ = child.start_kill();
    }

    let timeout = Duration::from_millis(stop_timeout_ms.max(1));
    if tokio::time::timeout(timeout, child.wait()).await.is_err() {
        #[cfg(unix)]
        if let Some(raw_pid) = child.id()
            && let Ok(pid_i32) = i32::try_from(raw_pid)
        {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid_i32),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
        let _ = child.start_kill();
        let _ = child.wait().await;
    }
}

fn emit_event(telemetry: &Option<Arc<TelemetrySession>>, name: &str, payload: serde_json::Value) {
    if let Some(t) = telemetry {
        t.publish(Event::new(Category::Process, name, payload));
    }
}
