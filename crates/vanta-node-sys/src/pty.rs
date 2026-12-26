use crate::fs::JailedFs;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use vanta_proto::{ErrorCode, VantaError};
use vanta_telemetry::{Category, Event, TelemetrySession};

const DEFAULT_MAX_BUFFER_BYTES: usize = 1024 * 1024;
const DEFAULT_SAFE_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PtySize {
    pub cols: u16,
    pub rows: u16,
}

impl PtySize {
    pub const fn new(cols: u16, rows: u16) -> Self {
        Self {
            cols: if cols == 0 { 1 } else { cols },
            rows: if rows == 0 { 1 } else { rows },
        }
    }
}

impl Default for PtySize {
    fn default() -> Self {
        Self { cols: 80, rows: 24 }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PtyOutput {
    pub bytes: Vec<u8>,
    pub eof: bool,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PtySessionHandle {
    pub id: String,
    pub command: String,
    pub pid: Option<u32>,
    pub size: PtySize,
    pub running: bool,
    pub exit_code: Option<i32>,
}

struct BoundedByteQueue {
    queue: VecDeque<u8>,
    max_bytes: usize,
    truncated: bool,
    eof: bool,
}

impl BoundedByteQueue {
    fn new(max_bytes: usize) -> Self {
        Self {
            queue: VecDeque::new(),
            max_bytes: max_bytes.max(1),
            truncated: false,
            eof: false,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        if self.queue.len() >= self.max_bytes {
            self.truncated = true;
            return;
        }
        let remaining = self.max_bytes - self.queue.len();
        if chunk.len() <= remaining {
            self.queue.extend(chunk);
        } else {
            self.queue.extend(&chunk[..remaining]);
            self.truncated = true;
        }
    }

    fn drain(&mut self, max_bytes: usize) -> PtyOutput {
        let take = max_bytes.min(self.queue.len());
        let bytes: Vec<u8> = self.queue.drain(..take).collect();
        let truncated = self.truncated;
        if self.queue.is_empty() {
            self.truncated = false;
        }
        PtyOutput {
            bytes,
            eof: self.eof && self.queue.is_empty(),
            truncated,
        }
    }
}

struct PtySessionState {
    handle: PtySessionHandle,
    output: BoundedByteQueue,
}

struct PtySession {
    state: Arc<Mutex<PtySessionState>>,
    pgid: AtomicU32,
    #[cfg(unix)]
    master: Mutex<Option<std::fs::File>>,
}

impl PtySession {
    fn kill_process_group(&self) {
        let pgid = self.pgid.swap(0, Ordering::AcqRel);
        #[cfg(unix)]
        if let Ok(pgid_i32) = i32::try_from(pgid)
            && pgid_i32 > 0
        {
            let pid = nix::unistd::Pid::from_raw(pgid_i32);
            let _ = nix::sys::signal::killpg(pid, nix::sys::signal::Signal::SIGKILL);
            let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL);
        }
        #[cfg(not(unix))]
        let _ = pgid;
    }

    fn close_master(&self) {
        #[cfg(unix)]
        {
            let _ = self.master.lock().take();
        }
    }

    fn wait_for_exit(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while self.state.lock().handle.running && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn snapshot(&self) -> PtySessionHandle {
        self.state.lock().handle.clone()
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        self.kill_process_group();
        self.close_master();
    }
}

pub struct PtyManager {
    jail: JailedFs,
    max_buffer_bytes: usize,
    next_id: AtomicU64,
    sessions: Mutex<BTreeMap<String, Arc<PtySession>>>,
    telemetry: Option<Arc<TelemetrySession>>,
}

impl PtyManager {
    pub fn new(jail_root: impl AsRef<Path>) -> Result<Self, VantaError> {
        Self::with_max_buffer_bytes(jail_root, DEFAULT_MAX_BUFFER_BYTES)
    }

    pub fn with_max_buffer_bytes(
        jail_root: impl AsRef<Path>,
        max_buffer_bytes: usize,
    ) -> Result<Self, VantaError> {
        let jail = JailedFs::new(jail_root)?;
        Ok(Self {
            jail,
            max_buffer_bytes: max_buffer_bytes.max(64),
            next_id: AtomicU64::new(1),
            sessions: Mutex::new(BTreeMap::new()),
            telemetry: None,
        })
    }

    pub fn with_telemetry(mut self, telemetry: Arc<TelemetrySession>) -> Self {
        self.telemetry = Some(telemetry);
        self
    }

    pub fn spawn(
        &self,
        cmd: &str,
        args: &[String],
        cwd_within_jail: &str,
        size: PtySize,
    ) -> Result<PtySessionHandle, VantaError> {
        if cmd.trim().is_empty() {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "command must not be empty",
            ));
        }
        let cwd = self.jail.resolve_existing_dir(cwd_within_jail)?;
        let size = PtySize::new(size.cols, size.rows);

        #[cfg(unix)]
        {
            self.spawn_unix(cmd, args, &cwd, size)
        }

        #[cfg(not(unix))]
        {
            let _ = (args, cwd, size);
            Err(VantaError::new(
                ErrorCode::Internal,
                "PTY sessions are only supported on Unix platforms",
            ))
        }
    }

    #[cfg(unix)]
    fn spawn_unix(
        &self,
        cmd: &str,
        args: &[String],
        cwd: &Path,
        size: PtySize,
    ) -> Result<PtySessionHandle, VantaError> {
        use std::io::Read;
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};

        let (master_fd, slave_fd) = open_pty_pair(size)?;

        let slave_in = slave_fd.try_clone().map_err(|err| {
            VantaError::new(
                ErrorCode::Internal,
                format!("failed to clone PTY slave for stdin: {err}"),
            )
        })?;
        let slave_out = slave_fd.try_clone().map_err(|err| {
            VantaError::new(
                ErrorCode::Internal,
                format!("failed to clone PTY slave for stdout: {err}"),
            )
        })?;
        let slave_err = slave_fd;

        let use_setsid = cfg!(target_os = "linux") && Path::new("/usr/bin/setsid").is_file();
        let mut command = if use_setsid {
            let mut c = Command::new("/usr/bin/setsid");
            c.arg("-c").arg("--").arg(cmd).args(args);
            c
        } else {
            let mut c = Command::new(cmd);
            c.args(args);
            c.process_group(0);
            c
        };
        command
            .env_clear()
            .env("PATH", DEFAULT_SAFE_PATH)
            .env("LANG", "C.UTF-8")
            .env("TERM", "xterm-256color")
            .env("HOME", self.jail.root())
            .env("COLUMNS", size.cols.to_string())
            .env("LINES", size.rows.to_string())
            .current_dir(cwd)
            .stdin(Stdio::from(slave_in))
            .stdout(Stdio::from(slave_out))
            .stderr(Stdio::from(slave_err));

        let mut child = command.spawn().map_err(|err| {
            VantaError::new(
                ErrorCode::Internal,
                format!("failed to spawn PTY command '{cmd}': {err}"),
            )
        })?;

        let pid = child.id();
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        let id = format!("pty-{seq}");

        let master_file = std::fs::File::from(master_fd);
        let mut reader_file = master_file.try_clone().map_err(|err| {
            let _ = child.kill();
            let _ = child.wait();
            VantaError::new(
                ErrorCode::Internal,
                format!("failed to clone PTY master fd: {err}"),
            )
        })?;

        let handle = PtySessionHandle {
            id: id.clone(),
            command: cmd.to_string(),
            pid: Some(pid),
            size,
            running: true,
            exit_code: None,
        };

        let state = Arc::new(Mutex::new(PtySessionState {
            handle: handle.clone(),
            output: BoundedByteQueue::new(self.max_buffer_bytes),
        }));

        let reader_state = Arc::clone(&state);
        std::thread::Builder::new()
            .name(format!("hb-pty-read-{seq}"))
            .spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match reader_file.read(&mut buf) {
                        Ok(0) | Err(_) => {
                            reader_state.lock().output.eof = true;
                            break;
                        }
                        Ok(n) => {
                            reader_state.lock().output.push(&buf[..n]);
                        }
                    }
                }
            })
            .map_err(|err| {
                let _ = child.kill();
                let _ = child.wait();
                VantaError::new(
                    ErrorCode::Internal,
                    format!("failed to spawn PTY reader thread: {err}"),
                )
            })?;

        let waiter_state = Arc::clone(&state);
        std::thread::Builder::new()
            .name(format!("hb-pty-wait-{seq}"))
            .spawn(move || {
                let code = child.wait().ok().and_then(|status| status.code());
                let mut guard = waiter_state.lock();
                guard.handle.running = false;
                guard.handle.exit_code = code;
            })
            .map_err(|err| {
                VantaError::new(
                    ErrorCode::Internal,
                    format!("failed to spawn PTY waiter thread: {err}"),
                )
            })?;

        let session = Arc::new(PtySession {
            state,
            pgid: AtomicU32::new(pid),
            master: Mutex::new(Some(master_file)),
        });

        self.sessions.lock().insert(id.clone(), session);
        self.emit(
            "pty.spawn",
            json!({ "id": id, "cmd": cmd, "pid": pid, "cols": size.cols, "rows": size.rows }),
        );
        Ok(handle)
    }

    pub fn write(&self, id: &str, bytes: &[u8]) -> Result<usize, VantaError> {
        let session = self.get_session(id)?;
        #[cfg(unix)]
        {
            use std::io::Write;
            let mut guard = session.master.lock();
            let master = guard.as_mut().ok_or_else(|| {
                VantaError::new(
                    ErrorCode::InvalidArgument,
                    format!("PTY session '{id}' is closed"),
                )
            })?;
            master.write_all(bytes).map_err(|err| {
                VantaError::new(
                    ErrorCode::Internal,
                    format!("failed writing to PTY '{id}': {err}"),
                )
            })?;
            master.flush().map_err(|err| {
                VantaError::new(
                    ErrorCode::Internal,
                    format!("failed flushing PTY '{id}': {err}"),
                )
            })?;
            Ok(bytes.len())
        }
        #[cfg(not(unix))]
        {
            let _ = (session, bytes);
            Err(VantaError::new(
                ErrorCode::Internal,
                "PTY sessions are only supported on Unix platforms",
            ))
        }
    }

    pub fn read(&self, id: &str, max_bytes: usize) -> Result<PtyOutput, VantaError> {
        let session = self.get_session(id)?;
        let output = session.state.lock().output.drain(max_bytes);
        Ok(output)
    }

    pub fn resize(&self, id: &str, cols: u16, rows: u16) -> Result<PtySize, VantaError> {
        let session = self.get_session(id)?;
        let size = PtySize::new(cols, rows);
        #[cfg(unix)]
        {
            let guard = session.master.lock();
            let master = guard.as_ref().ok_or_else(|| {
                VantaError::new(
                    ErrorCode::InvalidArgument,
                    format!("PTY session '{id}' is closed"),
                )
            })?;
            let winsize = rustix::termios::Winsize {
                ws_row: size.rows,
                ws_col: size.cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            rustix::termios::tcsetwinsize(master, winsize).map_err(|err| {
                VantaError::new(
                    ErrorCode::Internal,
                    format!("failed resizing PTY '{id}': {err}"),
                )
            })?;
            drop(guard);

            let pgid = session.pgid.load(Ordering::Acquire);
            if let Ok(pgid_i32) = i32::try_from(pgid)
                && pgid_i32 > 0
            {
                let _ = nix::sys::signal::killpg(
                    nix::unistd::Pid::from_raw(pgid_i32),
                    nix::sys::signal::Signal::SIGWINCH,
                );
            }

            session.state.lock().handle.size = size;
            self.emit(
                "pty.resize",
                json!({ "id": id, "cols": size.cols, "rows": size.rows }),
            );
            Ok(size)
        }
        #[cfg(not(unix))]
        {
            let _ = (session, size);
            Err(VantaError::new(
                ErrorCode::Internal,
                "PTY sessions are only supported on Unix platforms",
            ))
        }
    }

    pub fn kill(&self, id: &str) -> Result<PtySessionHandle, VantaError> {
        let session = self.get_session(id)?;
        session.kill_process_group();
        session.wait_for_exit(Duration::from_millis(500));
        let handle = session.snapshot();
        self.emit("pty.kill", json!({ "id": id, "pid": handle.pid }));
        Ok(handle)
    }

    pub fn close(&self, id: &str) -> Result<PtySessionHandle, VantaError> {
        let session = self.sessions.lock().remove(id).ok_or_else(|| {
            VantaError::new(ErrorCode::NotFound, format!("PTY session '{id}' not found"))
        })?;
        session.kill_process_group();
        session.close_master();
        session.wait_for_exit(Duration::from_millis(500));
        let handle = session.snapshot();
        self.emit("pty.close", json!({ "id": id, "pid": handle.pid }));
        Ok(handle)
    }

    pub fn status(&self, id: &str) -> Result<PtySessionHandle, VantaError> {
        let session = self.get_session(id)?;
        Ok(session.snapshot())
    }

    pub fn list(&self) -> Vec<PtySessionHandle> {
        self.sessions
            .lock()
            .values()
            .map(|s| s.snapshot())
            .collect()
    }

    fn get_session(&self, id: &str) -> Result<Arc<PtySession>, VantaError> {
        self.sessions.lock().get(id).cloned().ok_or_else(|| {
            VantaError::new(ErrorCode::NotFound, format!("PTY session '{id}' not found"))
        })
    }

    fn emit(&self, name: &str, payload: serde_json::Value) {
        if let Some(t) = &self.telemetry {
            t.publish(Event::new(Category::Process, name, payload));
        }
    }
}

impl Drop for PtyManager {
    fn drop(&mut self) {
        let sessions: Vec<Arc<PtySession>> = self.sessions.lock().values().cloned().collect();
        for session in sessions {
            session.kill_process_group();
            session.close_master();
        }
    }
}

#[cfg(unix)]
fn open_pty_pair(
    size: PtySize,
) -> Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd), VantaError> {
    use rustix::pty::{OpenptFlags, grantpt, openpt, unlockpt};
    use rustix::termios::{Winsize, tcsetwinsize};

    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "netbsd"))]
    let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
    #[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "netbsd")))]
    let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY;

    let master = openpt(flags).map_err(|err| {
        VantaError::new(
            ErrorCode::Internal,
            format!("failed to open PTY master: {err}"),
        )
    })?;
    grantpt(&master).map_err(|err| {
        VantaError::new(
            ErrorCode::Internal,
            format!("failed to grant PTY slave: {err}"),
        )
    })?;
    unlockpt(&master).map_err(|err| {
        VantaError::new(
            ErrorCode::Internal,
            format!("failed to unlock PTY slave: {err}"),
        )
    })?;

    let winsize = Winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    tcsetwinsize(&master, winsize).map_err(|err| {
        VantaError::new(
            ErrorCode::Internal,
            format!("failed to set initial PTY winsize: {err}"),
        )
    })?;

    #[cfg(target_os = "linux")]
    let slave = rustix::pty::ioctl_tiocgptpeer(&master, flags).map_err(|err| {
        VantaError::new(
            ErrorCode::Internal,
            format!("failed to open PTY slave via TIOCGPTPEER: {err}"),
        )
    })?;

    #[cfg(not(target_os = "linux"))]
    let slave = {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let path_cstr = rustix::pty::ptsname(&master, Vec::new()).map_err(|err| {
            VantaError::new(
                ErrorCode::Internal,
                format!("failed to resolve PTY slave path: {err}"),
            )
        })?;
        let path = OsStr::from_bytes(path_cstr.as_bytes());
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|err| {
                VantaError::new(
                    ErrorCode::Internal,
                    format!("failed to open PTY slave '{path:?}': {err}"),
                )
            })?;
        std::os::fd::OwnedFd::from(file)
    };

    Ok((master, slave))
}
