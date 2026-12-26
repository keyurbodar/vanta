use crate::discovery::EngineLocator;
use crate::engines::{needs_profile, reports_port};
use crate::plan::{ControlProtocol, LaunchPlan, ProfileFile, build_launch_plan};
use crate::probe::{ProbeConfig, retry, wait_for_bidi, wait_for_cdp};
use crate::wire::{WsClient, parse_ws_url};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::VecDeque;
use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStderr, Command};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use vanta_proto::{ErrorCode, VantaError};

const PORT_FILE: &str = "DevToolsActivePort";
const STDERR_TAIL: usize = 4 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineEndpoint {
    pub protocol: ControlProtocol,
    pub port: u16,
    pub ws_url: String,

    pub browser_version: Option<String>,
    pub user_agent: Option<String>,
}

pub trait EngineProcess: std::fmt::Debug + Send + 'static {
    fn pid(&self) -> Option<u32>;

    fn is_alive(&mut self) -> bool;

    fn shutdown(self) -> impl Future<Output = Result<(), VantaError>> + Send;
}

pub trait EngineLauncher: Send + Sync + 'static {
    type Process: EngineProcess;

    fn launch(
        &self,
        plan: &LaunchPlan,
    ) -> impl Future<Output = Result<LaunchedEngine<Self::Process>, VantaError>> + Send;
}

#[derive(Debug)]
pub struct LaunchedEngine<P> {
    pub endpoint: EngineEndpoint,
    pub process: P,
}

#[derive(Debug, Clone)]
pub struct TokioProcessLauncher {
    pub locator: EngineLocator,
    pub probe: ProbeConfig,

    pub shutdown_grace: Duration,
}

impl TokioProcessLauncher {
    pub fn new(locator: EngineLocator) -> Self {
        Self {
            locator,
            probe: ProbeConfig::default(),
            shutdown_grace: Duration::from_secs(3),
        }
    }

    pub fn from_env() -> Self {
        Self::new(EngineLocator::from_env())
    }

    fn prepare(&self, plan: &LaunchPlan) -> Result<(LaunchPlan, Profile), VantaError> {
        let mut options = plan.options().clone();
        let engine = options.engine;
        if options.binary.is_none() {
            options.binary = Some(self.locator.locate(engine)?);
        }

        let profile = match &options.user_data_dir {
            Some(dir) => {
                std::fs::create_dir_all(dir).map_err(|error| profile_error(dir, error))?;
                Profile::default()
            }
            None if needs_profile(engine) => {
                let dir = create_private_dir()?;
                options.user_data_dir = Some(dir.clone());
                Profile {
                    throwaway: Some(dir),
                }
            }
            None => Profile::default(),
        };

        if options.debug_port != 0 {
            free_port(options.debug_port)?;
        } else if reports_port(engine) {
            if let Some(dir) = &options.user_data_dir {
                remove_if_present(&dir.join(PORT_FILE))?;
            }
        } else {
            options.debug_port = free_port(0)?;
        }

        let plan = build_launch_plan(options)?;
        if let Some(dir) = &plan.options().user_data_dir {
            for file in plan.profile_files() {
                write_managed_block(dir, file)?;
            }
        }
        Ok((plan, profile))
    }

    async fn wait_ready(&self, plan: &LaunchPlan) -> Result<EngineEndpoint, VantaError> {
        let deadline = Instant::now() + self.probe.timeout;
        let port = match (plan.options().debug_port, &plan.options().user_data_dir) {
            (0, Some(dir)) => {
                let file = dir.join(PORT_FILE);
                retry(&self.probe, "debugging port", || read_port(&file)).await?
            }
            (port, _) => port,
        };
        let probe = ProbeConfig {
            timeout: deadline.saturating_duration_since(Instant::now()),
            ..self.probe
        };
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        match plan.protocol() {
            ControlProtocol::Cdp => {
                let version = wait_for_cdp(addr, &probe).await?;
                Ok(EngineEndpoint {
                    protocol: ControlProtocol::Cdp,
                    port,
                    ws_url: version.web_socket_debugger_url,
                    browser_version: Some(version.browser),
                    user_agent: version.user_agent,
                })
            }
            ControlProtocol::WebDriverBidi => Ok(EngineEndpoint {
                protocol: ControlProtocol::WebDriverBidi,
                port,
                ws_url: wait_for_bidi(addr, &probe).await?,
                browser_version: None,
                user_agent: None,
            }),
        }
    }
}

impl EngineLauncher for TokioProcessLauncher {
    type Process = TokioEngineProcess;

    async fn launch(&self, plan: &LaunchPlan) -> Result<LaunchedEngine<Self::Process>, VantaError> {
        let started = Instant::now();
        let engine = plan.engine();
        let (plan, profile) = self.prepare(plan)?;
        let mut child = Command::new(plan.program())
            .args(plan.args())
            .envs(plan.env().iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| {
                VantaError::with_detail(
                    ErrorCode::NotFound,
                    format!("could not start {engine}"),
                    format!("{}: {error}", plan.program().display()),
                )
            })?;
        let stderr = StderrTail::collect(child.stderr.take());
        let mut process = TokioEngineProcess {
            child,
            stderr,
            profile,
            quit_url: None,
            shutdown_grace: self.shutdown_grace,
        };

        let outcome = tokio::select! {
            biased;
            status = process.child.wait() => Err(VantaError::new(
                ErrorCode::TargetCrashed,
                match status {
                    Ok(status) => format!("{engine} exited before it was ready ({status})"),
                    Err(error) => format!("lost track of {engine}: {error}"),
                },
            )),
            endpoint = self.wait_ready(&plan) => endpoint,
        };
        match outcome {
            Ok(endpoint) => {
                tracing::debug!(
                    %engine,
                    port = endpoint.port,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "engine ready"
                );
                if endpoint.protocol == ControlProtocol::Cdp {
                    process.quit_url = Some(endpoint.ws_url.clone());
                }
                Ok(LaunchedEngine { endpoint, process })
            }
            Err(mut error) => {
                let stderr = process.stderr.finish().await;
                if let Err(cleanup) = process.shutdown().await {
                    tracing::warn!(%engine, %cleanup, "cleanup after failed launch");
                }
                if !stderr.is_empty() {
                    let cause = error.detail.take().unwrap_or_default();
                    error.detail = Some(format!("{cause}\nstderr: {stderr}").trim().to_string());
                }
                Err(error)
            }
        }
    }
}

#[derive(Debug)]
pub struct TokioEngineProcess {
    child: Child,
    stderr: StderrTail,
    profile: Profile,
    quit_url: Option<String>,
    shutdown_grace: Duration,
}

impl EngineProcess for TokioEngineProcess {
    fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    async fn shutdown(mut self) -> Result<(), VantaError> {
        if self.is_alive()
            && let Some(url) = self.quit_url.take()
        {
            let quit = async {
                if request_quit(&url).await {
                    let _ = self.child.wait().await;
                }
            };
            if tokio::time::timeout(self.shutdown_grace, quit)
                .await
                .is_err()
            {
                tracing::debug!("engine did not close in time; killing it");
            }
        }
        if self.is_alive() {
            self.child.kill().await.map_err(|error| {
                VantaError::new(
                    ErrorCode::Internal,
                    format!("could not kill engine: {error}"),
                )
            })?;
        }
        self.profile.remove().await
    }
}

async fn request_quit(url: &str) -> bool {
    let Ok((addr, path)) = parse_ws_url(url) else {
        return false;
    };
    let Ok(mut client) = WsClient::connect(addr, path).await else {
        return false;
    };
    match client.call("Browser.close", &json!({})).await {
        Ok(_) => true,

        Err(error) => error.code == ErrorCode::TransportFailed,
    }
}

#[derive(Debug)]
struct StderrTail {
    tail: Arc<Mutex<VecDeque<u8>>>,
    task: Option<JoinHandle<()>>,
}

impl StderrTail {
    fn collect(stderr: Option<ChildStderr>) -> Self {
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let sink = Arc::clone(&tail);
        let task = stderr.map(|mut stderr| {
            tokio::spawn(async move {
                let mut chunk = [0; 1024];
                while let Ok(read @ 1..) = stderr.read(&mut chunk).await {
                    let mut tail = sink.lock().unwrap_or_else(PoisonError::into_inner);
                    tail.extend(&chunk[..read]);
                    let excess = tail.len().saturating_sub(STDERR_TAIL);
                    tail.drain(..excess);
                }
            })
        });
        Self { tail, task }
    }

    async fn finish(&mut self) -> String {
        if let Some(task) = self.task.take() {
            let _ = tokio::time::timeout(Duration::from_millis(100), task).await;
        }
        let tail = self.tail.lock().unwrap_or_else(PoisonError::into_inner);
        let bytes: Vec<u8> = tail.iter().copied().collect();
        String::from_utf8_lossy(&bytes).trim().to_string()
    }
}

#[derive(Debug, Default)]
struct Profile {
    throwaway: Option<PathBuf>,
}

impl Profile {
    async fn remove(&mut self) -> Result<(), VantaError> {
        let Some(dir) = &self.throwaway else {
            return Ok(());
        };

        let mut attempts = 0;
        loop {
            match tokio::fs::remove_dir_all(dir).await {
                Ok(()) => break,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                Err(_) if attempts < 20 => attempts += 1,
                Err(error) => return Err(profile_error(dir, error)),
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        self.throwaway = None;
        Ok(())
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        if let Some(dir) = &self.throwaway
            && let Err(error) = std::fs::remove_dir_all(dir)
        {
            tracing::warn!(dir = %dir.display(), %error, "throwaway profile left behind");
        }
    }
}

fn profile_error(path: &Path, error: std::io::Error) -> VantaError {
    VantaError::with_detail(
        ErrorCode::Internal,
        "could not prepare or clean the engine profile",
        format!("{}: {error}", path.display()),
    )
}

fn create_private_dir() -> Result<PathBuf, VantaError> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    loop {
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("vanta-engine-{}-{serial}", std::process::id()));
        match builder.create(&dir) {
            Ok(()) => return Ok(dir),

            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(profile_error(&dir, error)),
        }
    }
}

fn free_port(port: u16) -> Result<u16, VantaError> {
    TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .and_then(|listener| listener.local_addr())
        .map(|addr| addr.port())
        .map_err(|error| {
            VantaError::with_detail(
                ErrorCode::AlreadyExists,
                format!("debugging port {port} is not available"),
                error.to_string(),
            )
        })
}

fn remove_if_present(path: &Path) -> Result<(), VantaError> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(profile_error(path, error))
        }
        _ => Ok(()),
    }
}

async fn read_port(path: &Path) -> Result<u16, VantaError> {
    let not_ready = || VantaError::new(ErrorCode::NotReady, "engine has not published its port");
    let text = tokio::fs::read_to_string(path)
        .await
        .map_err(|_| not_ready())?;

    let (port, _) = text.split_once('\n').ok_or_else(not_ready)?;
    port.trim().parse().map_err(|_| not_ready())
}

fn write_managed_block(dir: &Path, file: &ProfileFile) -> Result<(), VantaError> {
    const BEGIN: &str = "// BEGIN vanta\n";
    const END: &str = "// END vanta\n";
    let path = dir.join(&file.name);
    let existing = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(profile_error(&path, error)),
    };
    let mut text = match (existing.find(BEGIN), existing.find(END)) {
        (Some(begin), Some(end)) if begin < end => {
            format!("{}{}", &existing[..begin], &existing[end + END.len()..])
        }
        _ => existing,
    };
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    let text = format!("{text}{BEGIN}{}{END}", file.contents);
    std::fs::write(&path, text).map_err(|error| profile_error(&path, error))
}
