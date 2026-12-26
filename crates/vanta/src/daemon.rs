use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use vanta_proto::{EngineKind, ErrorCode, VantaError};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

const HEALTH_CHECK_TIMEOUT: Duration = Duration::from_millis(750);
const STARTUP_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const STARTUP_POLL_INTERVAL: Duration = Duration::from_millis(50);
const STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

#[cfg(windows)]
const NODE_BIN_NAME: &str = "vanta-node.exe";
#[cfg(not(windows))]
const NODE_BIN_NAME: &str = "vanta-node";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalNodeState {
    pub pid: u32,
    pub bind_addr: String,
    pub api_token: String,
    pub jwt_secret: String,
    pub engine: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub running: bool,
    pub pid: Option<u32>,
    pub bind_addr: Option<String>,
    pub engine: Option<String>,
    pub state_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStopResult {
    pub stopped: bool,
    pub pid: Option<u32>,
    pub state_path: PathBuf,
}

pub fn vanta_home_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("VANTA_HOME")
        && !custom.trim().is_empty()
    {
        return PathBuf::from(custom);
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home).join(".vanta");
    }
    std::env::temp_dir().join(".vanta")
}

pub fn default_state_path() -> PathBuf {
    vanta_home_dir().join("local-node.json")
}

pub fn read_state_file(path: &Path) -> Result<Option<LocalNodeState>, VantaError> {
    match fs::read_to_string(path) {
        Ok(raw) => {
            let state = serde_json::from_str::<LocalNodeState>(&raw).map_err(|err| {
                VantaError::with_detail(
                    ErrorCode::Internal,
                    format!("invalid local daemon state file '{}'", path.display()),
                    err.to_string(),
                )
            })?;
            Ok(Some(state))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(VantaError::with_detail(
            ErrorCode::Internal,
            format!(
                "failed to read local daemon state file '{}'",
                path.display()
            ),
            err.to_string(),
        )),
    }
}

pub fn write_state_file(path: &Path, state: &LocalNodeState) -> Result<(), VantaError> {
    let parent = path.parent().ok_or_else(|| {
        VantaError::new(
            ErrorCode::Internal,
            format!("state path '{}' has no parent directory", path.display()),
        )
    })?;
    fs::create_dir_all(parent).map_err(|err| {
        VantaError::with_detail(
            ErrorCode::Internal,
            format!("failed to create state directory '{}'", parent.display()),
            err.to_string(),
        )
    })?;

    #[cfg(unix)]
    {
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }

    let payload = serde_json::to_vec_pretty(state).map_err(|err| {
        VantaError::with_detail(
            ErrorCode::Internal,
            "failed to serialize local daemon state",
            err.to_string(),
        )
    })?;

    let tmp_name = format!(
        ".local-node.{}.{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    );
    let tmp_path = parent.join(tmp_name);

    let mut open_opts = OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        open_opts.mode(0o600);
    }

    let mut file = open_opts.open(&tmp_path).map_err(|err| {
        VantaError::with_detail(
            ErrorCode::Internal,
            format!("failed to create temp state file '{}'", tmp_path.display()),
            err.to_string(),
        )
    })?;

    #[cfg(unix)]
    {
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600)).map_err(|err| {
            let _ = fs::remove_file(&tmp_path);
            VantaError::with_detail(
                ErrorCode::Internal,
                "failed to set 0600 permissions on local daemon state file",
                err.to_string(),
            )
        })?;
    }

    if let Err(err) = file.write_all(&payload).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(&tmp_path);
        return Err(VantaError::with_detail(
            ErrorCode::Internal,
            format!("failed to write temp state file '{}'", tmp_path.display()),
            err.to_string(),
        ));
    }
    drop(file);

    fs::rename(&tmp_path, path).map_err(|err| {
        let _ = fs::remove_file(&tmp_path);
        VantaError::with_detail(
            ErrorCode::Internal,
            format!(
                "failed to atomically replace state file '{}'",
                path.display()
            ),
            err.to_string(),
        )
    })?;

    Ok(())
}

pub async fn check_healthz(http: &reqwest::Client, bind_addr: &str) -> bool {
    let url = format!("http://{bind_addr}/healthz");
    match http.get(&url).timeout(HEALTH_CHECK_TIMEOUT).send().await {
        Ok(resp) => resp.status().is_success(),
        Err(_) => false,
    }
}

pub fn locate_node_binary() -> Result<PathBuf, VantaError> {
    let current_exe = std::env::current_exe().ok();
    let env_bin = std::env::var("VANTA_NODE_BIN").ok();
    let path_var = std::env::var_os("PATH");
    locate_node_binary_with(
        current_exe.as_deref(),
        env_bin.as_deref(),
        path_var.as_deref(),
    )
}

pub fn locate_node_binary_with(
    current_exe: Option<&Path>,
    env_bin: Option<&str>,
    path_var: Option<&OsStr>,
) -> Result<PathBuf, VantaError> {
    let mut searched = Vec::new();

    if let Some(exe) = current_exe
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(NODE_BIN_NAME);
        if sibling.is_file() {
            return Ok(sibling);
        }
        searched.push(format!("sibling({})", sibling.display()));
    }

    if let Some(raw) = env_bin
        && !raw.trim().is_empty()
    {
        let candidate = PathBuf::from(raw.trim());
        if candidate.is_file() {
            return Ok(candidate);
        }
        searched.push(format!("VANTA_NODE_BIN({})", candidate.display()));
    }

    if let Some(paths) = path_var {
        for dir in std::env::split_paths(paths) {
            let candidate = dir.join(NODE_BIN_NAME);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
        searched.push("PATH".to_owned());
    }

    Err(VantaError::with_detail(
        ErrorCode::NotReady,
        "local vanta-node binary not found; install vanta-node, set VANTA_NODE_BIN, or pass --ctl",
        format!("searched: {}", searched.join(", ")),
    ))
}

pub async fn ensure_local_node(
    http: &reqwest::Client,
    state_path: &Path,
    engine: EngineKind,
    node_bin_override: Option<&Path>,
) -> Result<LocalNodeState, VantaError> {
    if let Ok(Some(existing)) = read_state_file(state_path)
        && check_healthz(http, &existing.bind_addr).await
    {
        return Ok(existing);
    }

    let node_bin = match node_bin_override {
        Some(path) => {
            if path.is_file() {
                path.to_path_buf()
            } else {
                return Err(VantaError::with_detail(
                    ErrorCode::NotReady,
                    "configured local vanta-node binary not found",
                    path.display().to_string(),
                ));
            }
        }
        None => locate_node_binary()?,
    };

    let bind_addr = allocate_loopback_addr()?;
    let api_token = generate_random_hex_32()?;
    let jwt_secret = generate_random_hex_32()?;

    let mut cmd = Command::new(&node_bin);
    cmd.arg("serve")
        .arg("--bind")
        .arg(&bind_addr)
        .arg("--engine")
        .arg(engine.as_str())
        .arg("--headless");

    if should_pass_no_sandbox() {
        cmd.arg("--no-sandbox");
    }

    cmd.env("VANTA_API_TOKEN", &api_token)
        .env("VANTA_JWT_SECRET", &jwt_secret)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let mut child = cmd.spawn().map_err(|err| {
        VantaError::with_detail(
            ErrorCode::NotReady,
            format!("failed to spawn local vanta-node '{}'", node_bin.display()),
            err.to_string(),
        )
    })?;
    let pid = child.id();

    let deadline = Instant::now() + STARTUP_WAIT_TIMEOUT;
    loop {
        if check_healthz(http, &bind_addr).await {
            let state = LocalNodeState {
                pid,
                bind_addr,
                api_token,
                jwt_secret,
                engine: engine.as_str().to_owned(),
            };
            write_state_file(state_path, &state)?;

            return Ok(state);
        }

        if let Ok(Some(status)) = child.try_wait() {
            return Err(VantaError::with_detail(
                ErrorCode::NotReady,
                format!("local vanta-node exited prematurely ({status})"),
                format!("binary: {}", node_bin.display()),
            ));
        }

        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(VantaError::with_detail(
                ErrorCode::Timeout,
                format!(
                    "local vanta-node did not become healthy at http://{bind_addr}/healthz within {}s",
                    STARTUP_WAIT_TIMEOUT.as_secs()
                ),
                format!("binary: {}", node_bin.display()),
            ));
        }

        tokio::time::sleep(STARTUP_POLL_INTERVAL).await;
    }
}

pub async fn daemon_status(http: &reqwest::Client, state_path: &Path) -> DaemonStatus {
    match read_state_file(state_path) {
        Ok(Some(state)) if check_healthz(http, &state.bind_addr).await => DaemonStatus {
            running: true,
            pid: Some(state.pid),
            bind_addr: Some(state.bind_addr),
            engine: Some(state.engine),
            state_path: state_path.to_path_buf(),
        },
        _ => DaemonStatus {
            running: false,
            pid: None,
            bind_addr: None,
            engine: None,
            state_path: state_path.to_path_buf(),
        },
    }
}

pub async fn daemon_stop(
    http: &reqwest::Client,
    state_path: &Path,
) -> Result<DaemonStopResult, VantaError> {
    let Some(state) = read_state_file(state_path)? else {
        return Ok(DaemonStopResult {
            stopped: false,
            pid: None,
            state_path: state_path.to_path_buf(),
        });
    };

    let was_healthy = check_healthz(http, &state.bind_addr).await;
    if was_healthy {
        send_terminate_signal(state.pid);
        let deadline = Instant::now() + STOP_WAIT_TIMEOUT;
        while Instant::now() < deadline {
            if !check_healthz(http, &state.bind_addr).await {
                break;
            }
            tokio::time::sleep(STARTUP_POLL_INTERVAL).await;
        }
    }

    if let Err(err) = fs::remove_file(state_path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        return Err(VantaError::with_detail(
            ErrorCode::Internal,
            format!("failed to remove state file '{}'", state_path.display()),
            err.to_string(),
        ));
    }

    Ok(DaemonStopResult {
        stopped: was_healthy,
        pid: Some(state.pid),
        state_path: state_path.to_path_buf(),
    })
}

fn send_terminate_signal(pid: u32) {
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn allocate_loopback_addr() -> Result<String, VantaError> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|err| {
        VantaError::with_detail(
            ErrorCode::Internal,
            "failed to allocate local loopback port for vanta-node",
            err.to_string(),
        )
    })?;
    let addr = listener.local_addr().map_err(|err| {
        VantaError::with_detail(
            ErrorCode::Internal,
            "failed to read allocated loopback port",
            err.to_string(),
        )
    })?;
    Ok(format!("127.0.0.1:{}", addr.port()))
}

pub fn generate_random_hex_32() -> Result<String, VantaError> {
    let mut bytes = [0u8; 32];
    let mut file = File::open("/dev/urandom").map_err(|err| {
        VantaError::with_detail(
            ErrorCode::Internal,
            "failed to open /dev/urandom for token generation",
            err.to_string(),
        )
    })?;
    file.read_exact(&mut bytes).map_err(|err| {
        VantaError::with_detail(
            ErrorCode::Internal,
            "failed to read random bytes from /dev/urandom",
            err.to_string(),
        )
    })?;

    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    Ok(out)
}

pub fn should_pass_no_sandbox() -> bool {
    if let Ok(val) = std::env::var("VANTA_NO_SANDBOX") {
        let trimmed = val.trim();
        if trimmed == "1" || trimmed.eq_ignore_ascii_case("true") {
            return true;
        }
        if trimmed == "0" || trimmed.eq_ignore_ascii_case("false") {
            return false;
        }
    }

    if Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists() {
        return true;
    }

    if let Ok(v) = fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns")
        && v.trim() == "1"
    {
        return true;
    }

    if let Ok(v) = fs::read_to_string("/proc/sys/kernel/unprivileged_userns_clone")
        && v.trim() == "0"
    {
        return true;
    }

    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                let mut fields = rest.split_whitespace();
                let _real = fields.next();
                if fields.next() == Some("0") {
                    return true;
                }
            }
        }
    }

    false
}
