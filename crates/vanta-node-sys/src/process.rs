use crate::fs::JailedFs;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use vanta_proto::{ErrorCode, VantaError};
use vanta_telemetry::{Category, Event, TelemetrySession};

const DEFAULT_MAX_OUTPUT_BYTES: usize = 1024 * 1024;
const DEFAULT_SAFE_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

pub const MAX_FINISHED_PROCESSES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum ProcessSignal {
    SigInt,
    SigTerm,
    SigKill,
    SigHup,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnedProcessInfo {
    pub id: String,
    pub command: String,
    pub pid: Option<u32>,
    pub running: bool,
    pub exit_code: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessOutputChunk {
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
}

struct BoundedStreamBuffer {
    bytes: Vec<u8>,
    max_bytes: usize,
    truncated: bool,
}

impl BoundedStreamBuffer {
    fn new(max_bytes: usize) -> Self {
        Self {
            bytes: Vec::new(),
            max_bytes: max_bytes.max(1),
            truncated: false,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        if self.bytes.len() >= self.max_bytes {
            self.truncated = true;
            return;
        }
        let remaining = self.max_bytes - self.bytes.len();
        if chunk.len() <= remaining {
            self.bytes.extend_from_slice(chunk);
        } else {
            self.bytes.extend_from_slice(&chunk[..remaining]);
            self.truncated = true;
        }
    }

    fn drain_lossy(&mut self) -> (String, bool) {
        let s = String::from_utf8_lossy(&self.bytes).into_owned();
        self.bytes.clear();
        let trunc = self.truncated;
        self.truncated = false;
        (s, trunc)
    }
}

struct SpawnedProcessState {
    info: SpawnedProcessInfo,
    stdout: BoundedStreamBuffer,
    stderr: BoundedStreamBuffer,
}

struct ProcessGroupGuard {
    pgid: Option<u32>,
}

impl ProcessGroupGuard {
    fn new(leader_pid: Option<u32>) -> Self {
        Self { pgid: leader_pid }
    }

    fn kill(&mut self) {
        let pgid = self.pgid.take();
        #[cfg(unix)]
        if let Some(pgid) = pgid.and_then(|id| i32::try_from(id).ok()) {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(pgid),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
        #[cfg(not(unix))]
        let _ = pgid;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.kill();
    }
}

struct ProcessTable {
    entries: BTreeMap<String, Arc<Mutex<SpawnedProcessState>>>,
    finished_order: VecDeque<String>,
    max_finished: usize,
}

impl ProcessTable {
    fn new(max_finished: usize) -> Self {
        Self {
            entries: BTreeMap::new(),
            finished_order: VecDeque::new(),
            max_finished,
        }
    }

    fn insert(&mut self, id: String, state: Arc<Mutex<SpawnedProcessState>>) {
        self.entries.insert(id, state);
    }

    fn mark_finished(&mut self, id: String) {
        if !self.entries.contains_key(&id) {
            return;
        }
        self.finished_order.push_back(id);
        while self.finished_order.len() > self.max_finished {
            if let Some(oldest) = self.finished_order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
    }
}

pub struct ProcessRunner {
    jail: JailedFs,
    max_output_bytes: usize,
    next_id: AtomicU64,
    processes: Arc<Mutex<ProcessTable>>,
    telemetry: Option<Arc<TelemetrySession>>,
}

impl ProcessRunner {
    pub fn new(jail_root: impl AsRef<Path>) -> Result<Self, VantaError> {
        Self::with_max_output_bytes(jail_root, DEFAULT_MAX_OUTPUT_BYTES)
    }

    pub fn with_max_output_bytes(
        jail_root: impl AsRef<Path>,
        max_output_bytes: usize,
    ) -> Result<Self, VantaError> {
        let jail = JailedFs::new(jail_root)?;
        Ok(Self {
            jail,
            max_output_bytes: max_output_bytes.max(64),
            next_id: AtomicU64::new(1),
            processes: Arc::new(Mutex::new(ProcessTable::new(MAX_FINISHED_PROCESSES))),
            telemetry: None,
        })
    }

    pub fn with_telemetry(mut self, telemetry: Arc<TelemetrySession>) -> Self {
        self.telemetry = Some(telemetry);
        self
    }

    pub async fn exec(
        &self,
        cmd: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        cwd_within_jail: &str,
        timeout_ms: u64,
    ) -> Result<ExecOutput, VantaError> {
        if cmd.trim().is_empty() {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "command must not be empty",
            ));
        }
        let cwd = self.jail.resolve_existing_dir(cwd_within_jail)?;

        let mut command = Command::new(cmd);
        command
            .env_clear()
            .env("PATH", DEFAULT_SAFE_PATH)
            .env("LANG", "C.UTF-8")
            .env("HOME", self.jail.root())
            .args(args)
            .envs(env)
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);

        let mut child = command.spawn().map_err(|err| {
            VantaError::new(
                ErrorCode::Internal,
                format!("failed to spawn command '{cmd}': {err}"),
            )
        })?;

        let mut group = ProcessGroupGuard::new(child.id());

        let stdout_buf = Arc::new(Mutex::new(BoundedStreamBuffer::new(self.max_output_bytes)));
        let stderr_buf = Arc::new(Mutex::new(BoundedStreamBuffer::new(self.max_output_bytes)));

        let stdout_task = child
            .stdout
            .take()
            .map(|r| tokio::spawn(drain_pipe(r, Arc::clone(&stdout_buf))));
        let stderr_task = child
            .stderr
            .take()
            .map(|r| tokio::spawn(drain_pipe(r, Arc::clone(&stderr_buf))));

        let timeout = Duration::from_millis(timeout_ms.max(1));
        let (exit_code, timed_out) = match tokio::time::timeout(timeout, child.wait()).await {
            Ok(Ok(status)) => (status.code(), false),
            Ok(Err(err)) => {
                return Err(VantaError::new(
                    ErrorCode::Internal,
                    format!("failed waiting for command '{cmd}': {err}"),
                ));
            }
            Err(_) => {
                group.kill();
                let _ = child.kill().await;
                (None, true)
            }
        };

        if let Some(t) = stdout_task {
            let abort = t.abort_handle();
            if tokio::time::timeout(Duration::from_millis(200), t)
                .await
                .is_err()
            {
                abort.abort();
            }
        }
        if let Some(t) = stderr_task {
            let abort = t.abort_handle();
            if tokio::time::timeout(Duration::from_millis(200), t)
                .await
                .is_err()
            {
                abort.abort();
            }
        }

        group.kill();

        let (stdout, _) = stdout_buf.lock().drain_lossy();
        let (stderr, _) = stderr_buf.lock().drain_lossy();

        self.emit(
            "process.exec",
            json!({ "cmd": cmd, "exit_code": exit_code, "timed_out": timed_out }),
        );

        Ok(ExecOutput {
            exit_code,
            stdout,
            stderr,
            timed_out,
        })
    }

    pub async fn spawn(
        &self,
        cmd: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        cwd_within_jail: &str,
    ) -> Result<SpawnedProcessInfo, VantaError> {
        if cmd.trim().is_empty() {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "command must not be empty",
            ));
        }
        let cwd = self.jail.resolve_existing_dir(cwd_within_jail)?;

        let mut command = Command::new(cmd);
        command
            .env_clear()
            .env("PATH", DEFAULT_SAFE_PATH)
            .env("LANG", "C.UTF-8")
            .env("HOME", self.jail.root())
            .args(args)
            .envs(env)
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);

        let mut child = command.spawn().map_err(|err| {
            VantaError::new(
                ErrorCode::Internal,
                format!("failed to spawn command '{cmd}': {err}"),
            )
        })?;

        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        let id = format!("proc-{seq}");
        let pid = child.id();
        let mut group = ProcessGroupGuard::new(pid);

        let info = SpawnedProcessInfo {
            id: id.clone(),
            command: cmd.to_string(),
            pid,
            running: true,
            exit_code: None,
        };

        let state = Arc::new(Mutex::new(SpawnedProcessState {
            info: info.clone(),
            stdout: BoundedStreamBuffer::new(self.max_output_bytes),
            stderr: BoundedStreamBuffer::new(self.max_output_bytes),
        }));

        let stdout_task = child.stdout.take().map(|stdout_pipe| {
            let st = Arc::clone(&state);
            tokio::spawn(async move {
                drain_state_pipe(stdout_pipe, st, true).await;
            })
        });
        let stderr_task = child.stderr.take().map(|stderr_pipe| {
            let st = Arc::clone(&state);
            tokio::spawn(async move {
                drain_state_pipe(stderr_pipe, st, false).await;
            })
        });

        self.processes.lock().insert(id.clone(), Arc::clone(&state));

        let waiter_state = Arc::clone(&state);
        let waiter_table = Arc::clone(&self.processes);
        let waiter_id = id.clone();
        tokio::spawn(async move {
            let code = child.wait().await.ok().and_then(|s| s.code());

            group.kill();
            if let Some(t) = stdout_task {
                let abort = t.abort_handle();
                if tokio::time::timeout(Duration::from_millis(200), t)
                    .await
                    .is_err()
                {
                    abort.abort();
                }
            }
            if let Some(t) = stderr_task {
                let abort = t.abort_handle();
                if tokio::time::timeout(Duration::from_millis(200), t)
                    .await
                    .is_err()
                {
                    abort.abort();
                }
            }
            {
                let mut guard = waiter_state.lock();
                guard.info.running = false;
                guard.info.exit_code = code;
            }
            waiter_table.lock().mark_finished(waiter_id);
        });

        self.emit("process.spawn", json!({ "id": id, "cmd": cmd, "pid": pid }));
        Ok(info)
    }

    pub fn status(&self, process_id: &str) -> Result<SpawnedProcessInfo, VantaError> {
        let state = self.get_state(process_id)?;
        let info = state.lock().info.clone();
        Ok(info)
    }

    pub fn signal(&self, process_id: &str, signal: ProcessSignal) -> Result<(), VantaError> {
        let state = self.get_state(process_id)?;
        let (running, pid) = {
            let guard = state.lock();
            (guard.info.running, guard.info.pid)
        };
        if !running {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                format!("process '{process_id}' is no longer running"),
            ));
        }

        let raw_pid = pid.ok_or_else(|| {
            VantaError::new(
                ErrorCode::NotReady,
                format!("process '{process_id}' has no OS pid"),
            )
        })?;

        #[cfg(unix)]
        {
            let pid_i32 = i32::try_from(raw_pid).map_err(|_| {
                VantaError::new(ErrorCode::Internal, format!("pid {raw_pid} out of range"))
            })?;
            let nix_sig = match signal {
                ProcessSignal::SigInt => nix::sys::signal::Signal::SIGINT,
                ProcessSignal::SigTerm => nix::sys::signal::Signal::SIGTERM,
                ProcessSignal::SigKill => nix::sys::signal::Signal::SIGKILL,
                ProcessSignal::SigHup => nix::sys::signal::Signal::SIGHUP,
            };
            nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pid_i32), nix_sig).map_err(
                |err| {
                    VantaError::new(
                        ErrorCode::Internal,
                        format!("failed to send {signal:?} to '{process_id}': {err}"),
                    )
                },
            )?;
            Ok(())
        }

        #[cfg(not(unix))]
        {
            let _ = (raw_pid, signal);
            Err(VantaError::new(
                ErrorCode::Internal,
                "POSIX signaling is only supported on Unix platforms",
            ))
        }
    }

    pub async fn kill(&self, process_id: &str) -> Result<SpawnedProcessInfo, VantaError> {
        let state = self.get_state(process_id)?;
        let running = state.lock().info.running;
        if running {
            let _ = self.signal(process_id, ProcessSignal::SigKill);
            for _ in 0..50 {
                if !state.lock().info.running {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        let info = state.lock().info.clone();
        Ok(info)
    }

    pub fn read_output(&self, process_id: &str) -> Result<ProcessOutputChunk, VantaError> {
        let state = self.get_state(process_id)?;
        let mut guard = state.lock();
        let (stdout, out_trunc) = guard.stdout.drain_lossy();
        let (stderr, err_trunc) = guard.stderr.drain_lossy();
        Ok(ProcessOutputChunk {
            stdout,
            stderr,
            truncated: out_trunc || err_trunc,
        })
    }

    pub fn list(&self) -> Vec<SpawnedProcessInfo> {
        let states: Vec<Arc<Mutex<SpawnedProcessState>>> = {
            let table = self.processes.lock();
            table.entries.values().cloned().collect()
        };
        states.into_iter().map(|s| s.lock().info.clone()).collect()
    }

    fn get_state(&self, process_id: &str) -> Result<Arc<Mutex<SpawnedProcessState>>, VantaError> {
        self.processes
            .lock()
            .entries
            .get(process_id)
            .cloned()
            .ok_or_else(|| {
                VantaError::new(
                    ErrorCode::NotFound,
                    format!("process '{process_id}' not found"),
                )
            })
    }

    fn emit(&self, name: &str, payload: serde_json::Value) {
        if let Some(t) = &self.telemetry {
            t.publish(Event::new(Category::Process, name, payload));
        }
    }
}

async fn drain_pipe<R: AsyncRead + Unpin>(mut reader: R, buf: Arc<Mutex<BoundedStreamBuffer>>) {
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                buf.lock().push(&chunk[..n]);
            }
        }
    }
}

async fn drain_state_pipe<R: AsyncRead + Unpin>(
    mut reader: R,
    state: Arc<Mutex<SpawnedProcessState>>,
    is_stdout: bool,
) {
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let mut guard = state.lock();
                if is_stdout {
                    guard.stdout.push(&chunk[..n]);
                } else {
                    guard.stderr.push(&chunk[..n]);
                }
            }
        }
    }
}
