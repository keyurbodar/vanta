use crate::browser::args::{
    field, flag, invalid, not_found, required, strings, text, unknown_action, unsigned,
};
use crate::runtime::NodeRuntime;
use crate::script_exec::NodeScriptExecutor;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use vanta_node_sys::{
    JailedFs, PtyManager, PtySize, RecordingConfig, RecordingInfo, VideoInputFormat,
};
use vanta_proto::{ErrorCode, RenderMode, VantaError};
use vanta_script::{BatchPlan, ScriptLimits, run_batch, run_script};
use vanta_telemetry::{Category, Event};

const DEFAULT_TIMEOUT_MS: u64 = 30_000;

const PTY_CHUNK: usize = 64 * 1024;
const MAX_WATCH_EVENTS: usize = 256;

#[derive(Debug, Deserialize)]
pub(crate) struct RecordingStart {
    #[serde(alias = "recorder_id")]
    id: String,
    #[serde(default, alias = "path")]
    output_path: Option<PathBuf>,
    #[serde(default)]
    display: Option<String>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    #[serde(default)]
    fps: Option<u32>,
    #[serde(default)]
    crf: Option<u8>,
    #[serde(default)]
    input_format: Option<VideoInputFormat>,
    #[serde(default)]
    max_duration_secs: Option<u64>,
}

fn recording_path(fs: &JailedFs, wanted: &Path) -> Result<PathBuf, VantaError> {
    let denied = || {
        VantaError::new(
            ErrorCode::PolicyDenied,
            "recordings must stay in the jail root",
        )
    };
    let relative = if wanted.is_absolute() {
        wanted.strip_prefix(fs.root()).map_err(|_| denied())?
    } else {
        wanted
    };
    let name = relative.file_name().ok_or_else(denied)?;
    let parent = relative
        .parent()
        .and_then(Path::to_str)
        .ok_or_else(|| invalid("recording path must be UTF-8"))?;
    if !parent.is_empty() {
        fs.mkdir(parent, true)?;
    }
    let path = fs.resolve_existing_dir(parent)?.join(name);

    if path.is_symlink() {
        return Err(denied());
    }
    Ok(path)
}

fn to_value(value: impl Serialize) -> Result<Value, VantaError> {
    serde_json::to_value(value).map_err(|error| {
        VantaError::with_detail(
            ErrorCode::Internal,
            "could not encode the result",
            error.to_string(),
        )
    })
}

fn joined<T>(result: Result<T, tokio::task::JoinError>) -> Result<T, VantaError> {
    result.map_err(|error| {
        VantaError::with_detail(ErrorCode::Internal, "worker task failed", error.to_string())
    })
}

impl NodeRuntime {
    pub(crate) async fn node_command(
        &self,
        name: &str,
        args: &Value,
        session_id: &str,
        timeout_ms: u64,
    ) -> Option<Result<Value, VantaError>> {
        let timeout_ms = if timeout_ms == 0 {
            DEFAULT_TIMEOUT_MS
        } else {
            timeout_ms
        };
        Some(match name {
            "fs" => self.fs_command(args, timeout_ms).await,
            "proc" => self.proc_command(args, timeout_ms).await,
            "record" => self.record_command(args).await,
            "run" | "script" => self.run_command(args, session_id).await,
            "batch" => self.batch_command(args, session_id).await,
            "session" => self.session_command(args, session_id).await,
            "fetch" | "profile" | "auth" | "vps" | "flow" => Err(VantaError::new(
                ErrorCode::UnsupportedByEngine,
                format!("'{name}' is a control-plane command; send it to vanta-ctl, not to a node"),
            )),
            _ => return None,
        })
    }

    async fn fs_command(&self, args: &Value, timeout_ms: u64) -> Result<Value, VantaError> {
        let action = required(args, &["action"])?;
        if action == "watch" {
            let path = text(args, &["path"]).unwrap_or_default();
            let mut watcher = self.fs().watch(path, MAX_WATCH_EVENTS)?;
            let first =
                tokio::time::timeout(Duration::from_millis(timeout_ms), watcher.recv()).await;
            let mut events: Vec<_> = first.ok().flatten().into_iter().collect();
            while let Some(event) = watcher.try_recv() {
                events.push(event);
            }
            return Ok(json!({ "events": events }));
        }

        let (fs, args) = (self.fs().clone(), args.clone());
        joined(tokio::task::spawn_blocking(move || fs_action(&fs, &args)).await)?
    }

    async fn proc_command(&self, args: &Value, timeout_ms: u64) -> Result<Value, VantaError> {
        let runner = self.process_runner();
        let id = || required(args, &["id", "process_id"]);
        let action = required(args, &["action"])?;
        match action {
            "exec" | "spawn" => {
                let (command, argv) = command_line(required(args, &["command", "cmd"])?, args);
                let env: BTreeMap<String, String> = match field(args, &["env"]) {
                    Some(env) => serde_json::from_value(env.clone())
                        .map_err(|error| invalid(format!("invalid 'env': {error}")))?,
                    None => BTreeMap::new(),
                };
                let cwd = text(args, &["cwd"]).unwrap_or_default();
                if action == "exec" {
                    to_value(runner.exec(command, &argv, &env, cwd, timeout_ms).await?)
                } else {
                    to_value(runner.spawn(command, &argv, &env, cwd).await?)
                }
            }
            "pty" | "stdin" | "stdout" | "resize" | "close" => self.pty_command(action, args).await,
            "kill" | "status" if id()?.starts_with("pty-") => self.pty_command(action, args).await,
            "status" => to_value(runner.status(id()?)?),
            "output" | "read" => to_value(runner.read_output(id()?)?),
            "kill" => to_value(runner.kill(id()?).await?),
            "list" => Ok(json!({ "processes": runner.list(), "ptys": self.ptys().list() })),
            other => Err(unknown_action(
                "proc",
                other,
                "exec, spawn, status, output, kill, list, pty, stdin, stdout, resize, close",
            )),
        }
    }

    async fn pty_command(&self, action: &str, args: &Value) -> Result<Value, VantaError> {
        let ptys = Arc::clone(self.ptys());
        let (action, args) = (action.to_owned(), args.clone());

        joined(tokio::task::spawn_blocking(move || pty_action(&ptys, &action, &args)).await)?
    }

    pub(crate) async fn start_recording(
        &self,
        request: RecordingStart,
    ) -> Result<RecordingInfo, VantaError> {
        let wanted = request
            .output_path
            .unwrap_or_else(|| format!("recording-{}.mp4", request.id).into());
        let mut config = RecordingConfig {
            output_path: recording_path(self.fs(), &wanted)?,
            max_duration_secs: request.max_duration_secs,
            ..RecordingConfig::default()
        };
        if let Some(display) = request.display.or_else(|| self.config().display.clone()) {
            config.display = display;
        }
        if self.config().render_mode == RenderMode::Headful {
            let screen = self.config().screen_size;
            (config.width, config.height) = (screen.width.into(), screen.height.into());
        }
        config.width = request.width.unwrap_or(config.width);
        config.height = request.height.unwrap_or(config.height);
        config.fps = request.fps.unwrap_or(config.fps);
        config.crf = request.crf.unwrap_or(config.crf);
        config.input_format = request.input_format.unwrap_or(config.input_format);
        self.recordings().start(request.id, config).await
    }

    async fn record_command(&self, args: &Value) -> Result<Value, VantaError> {
        let id = text(args, &["recorder_id", "id"]).unwrap_or("default");
        let recordings = self.recordings();
        let file = || -> Result<String, VantaError> {
            let path = recordings.get(id)?.config.output_path;
            let relative = path.strip_prefix(self.fs().root()).ok();
            relative
                .and_then(Path::to_str)
                .map(str::to_owned)
                .ok_or_else(|| not_found("the recording has no file in the jail"))
        };
        match required(args, &["action"])? {
            "start" => {
                let mut request = args.clone();
                if let Some(request) = request.as_object_mut() {
                    request.remove("id");
                    request.insert("recorder_id".to_owned(), json!(id));
                }
                let request = serde_json::from_value(request)
                    .map_err(|error| invalid(format!("invalid recording: {error}")))?;
                to_value(self.start_recording(request).await?)
            }
            "stop" => to_value(recordings.stop(id).await?),
            "status" => to_value(recordings.get(id)?),
            "list" => Ok(json!({ "recordings": recordings.list() })),
            "mark" => {
                recordings.get(id)?;
                let label = text(args, &["label", "name", "text"]).unwrap_or_default();
                self.telemetry().publish(Event::new(
                    Category::System,
                    "recording.mark",
                    json!({ "id": id, "label": label }),
                ));
                Ok(json!({ "marked": true, "id": id, "label": label }))
            }
            "download" => {
                let path = file()?;
                let bytes = self.fs().read(&path)?;
                Ok(json!({
                    "path": path,
                    "size_bytes": bytes.len(),
                    "data_base64": BASE64.encode(bytes),
                }))
            }
            "delete" => {
                if recordings.get(id)?.state == vanta_node_sys::RecordingState::Recording {
                    return Err(VantaError::new(
                        ErrorCode::NotReady,
                        format!("recording '{id}' is still running; stop it first"),
                    ));
                }
                let path = file()?;
                self.fs().delete(&path, false)?;
                Ok(json!({ "deleted": true, "path": path }))
            }
            other => Err(unknown_action(
                "record",
                other,
                "start, stop, status, list, mark, download, delete",
            )),
        }
    }

    async fn run_command(&self, args: &Value, session_id: &str) -> Result<Value, VantaError> {
        let source = match (text(args, &["script", "source"]), text(args, &["path"])) {
            (Some(source), _) => source.to_owned(),
            (None, Some(path)) => String::from_utf8(self.fs().read(path)?)
                .map_err(|_| invalid("the script file is not UTF-8"))?,
            (None, None) => return Err(invalid("missing 'script' or 'path'")),
        };
        let limits = script_limits(args);
        let mut executor = NodeScriptExecutor::new(self.clone(), Some(session_id.to_owned()));
        let result =
            tokio::task::spawn_blocking(move || run_script(&source, &limits, &mut executor)).await;
        to_value(joined(result)?)
    }

    async fn batch_command(&self, args: &Value, session_id: &str) -> Result<Value, VantaError> {
        let steps = field(args, &["steps", "plan"]).ok_or_else(|| invalid("missing 'steps'"))?;
        let plan: BatchPlan = serde_json::from_value(steps.clone())
            .map_err(|error| invalid(format!("invalid batch steps: {error}")))?;
        let limits = script_limits(args);
        let mut executor = NodeScriptExecutor::new(self.clone(), Some(session_id.to_owned()));
        let result =
            tokio::task::spawn_blocking(move || run_batch(&plan, &limits, &mut executor)).await;
        to_value(joined(result)?)
    }

    async fn session_command(&self, args: &Value, session_id: &str) -> Result<Value, VantaError> {
        let id = text(args, &["id"]).unwrap_or(session_id);
        match required(args, &["action"])? {
            "list" => Ok(json!({ "sessions": self.browsers().list_sessions() })),
            "inspect" | "info" => self
                .browsers()
                .list_sessions()
                .into_iter()
                .find(|session| session["id"] == id)
                .ok_or_else(|| not_found(format!("browser session '{id}' not found"))),
            "close" => {
                self.close_session(id, 0).await?;
                Ok(json!({ "closed": true, "session_id": id }))
            }
            "takeover" => {
                let snap = self.control(id).take_over().await?;
                Ok(json!({
                    "session_id": id,
                    "control_mode": snap.mode,
                    "generation": snap.generation,
                }))
            }
            "release" => {
                let snap = self.control(id).release_human_control()?;
                Ok(json!({
                    "session_id": id,
                    "control_mode": snap.mode,
                    "generation": snap.generation,
                }))
            }
            "read_only" | "read-only" => {
                let snap = self.lock_session_read_only(id);
                Ok(json!({
                    "session_id": id,
                    "control_mode": snap.mode,
                    "generation": snap.generation,
                }))
            }
            action @ ("url" | "mint" | "escalate" | "hibernate" | "resume") => {
                Err(VantaError::new(
                    ErrorCode::UnsupportedByEngine,
                    format!("'session {action}' is the control plane's; send it to vanta-ctl"),
                ))
            }
            other => Err(unknown_action(
                "session",
                other,
                "list, inspect, close, takeover, release, read_only",
            )),
        }
    }
}

fn command_line<'a>(command: &'a str, args: &Value) -> (&'a str, Vec<String>) {
    let argv = strings(args, &["args"]);
    if argv.is_empty() && command.trim().contains(char::is_whitespace) {
        return ("sh", vec!["-c".to_owned(), command.to_owned()]);
    }
    (command, argv)
}

fn pty_action(ptys: &PtyManager, action: &str, args: &Value) -> Result<Value, VantaError> {
    let id = || required(args, &["id", "process_id"]);
    let cells = |name: &str| match field(args, &[name]) {
        None => Ok(None),
        Some(_) => unsigned(args, &[name])
            .and_then(|n| u16::try_from(n).ok())
            .filter(|n| *n > 0)
            .map(Some)
            .ok_or_else(|| invalid(format!("'{name}' must be from 1 to 65535"))),
    };
    match action {
        "pty" => {
            if field(args, &["env"]).is_some() {
                return Err(invalid(
                    "a pty takes no 'env'; export variables in its shell",
                ));
            }
            let command = text(args, &["command", "cmd"]).unwrap_or("sh");
            let (command, argv) = command_line(command, args);
            let cwd = text(args, &["cwd"]).unwrap_or_default();
            let default = PtySize::default();
            let size = PtySize::new(
                cells("cols")?.unwrap_or(default.cols),
                cells("rows")?.unwrap_or(default.rows),
            );
            to_value(ptys.spawn(command, &argv, cwd, size)?)
        }
        "stdin" => {
            let bytes = match text(args, &["data_base64"]) {
                Some(encoded) => BASE64
                    .decode(encoded)
                    .map_err(|error| invalid(format!("invalid 'data_base64': {error}")))?,
                None => required(args, &["data", "text"])?.as_bytes().to_vec(),
            };
            Ok(json!({ "id": id()?, "written": ptys.write(id()?, &bytes)? }))
        }
        "stdout" => {
            let most = unsigned(args, &["max_bytes"])
                .and_then(|n| usize::try_from(n).ok())
                .map_or(PTY_CHUNK, |n| n.clamp(1, PTY_CHUNK));
            let output = ptys.read(id()?, most)?;
            Ok(json!({
                "id": id()?,
                "data": String::from_utf8_lossy(&output.bytes),
                "data_base64": BASE64.encode(&output.bytes),
                "eof": output.eof,
                "truncated": output.truncated,
            }))
        }
        "resize" => {
            let (Some(cols), Some(rows)) = (cells("cols")?, cells("rows")?) else {
                return Err(invalid("missing 'cols' or 'rows'"));
            };
            to_value(ptys.resize(id()?, cols, rows)?)
        }
        "status" => to_value(ptys.status(id()?)?),

        "kill" => to_value(ptys.kill(id()?)?),
        "close" => to_value(ptys.close(id()?)?),
        other => Err(unknown_action(
            "proc",
            other,
            "pty, stdin, stdout, resize, kill, close",
        )),
    }
}

fn script_limits(args: &Value) -> ScriptLimits {
    let mut limits = ScriptLimits::default();
    if let Some(steps) = field(args, &["max_steps", "max_tool_calls"]).and_then(Value::as_u64) {
        limits.max_tool_calls = usize::try_from(steps).unwrap_or(usize::MAX);
    }
    if field(args, &["tools"]).is_some() {
        limits = limits.with_allowed_tools(strings(args, &["tools"]));
    }
    limits
}

fn fs_action(fs: &JailedFs, args: &Value) -> Result<Value, VantaError> {
    let path = || required(args, &["path"]);
    let action = required(args, &["action"])?;
    match action {
        "list" | "ls" => {
            let path = text(args, &["path"]).unwrap_or_default();
            Ok(json!({ "entries": fs.list(path)? }))
        }
        "stat" => to_value(fs.stat(path()?)?),
        "read" | "cat" => {
            let bytes = fs.read(path()?)?;
            Ok(json!({
                "path": path()?,
                "size_bytes": bytes.len(),
                "content": String::from_utf8_lossy(&bytes),
                "content_base64": BASE64.encode(&bytes),
            }))
        }
        "write" => {
            let bytes = match text(args, &["content_base64"]) {
                Some(encoded) => BASE64
                    .decode(encoded)
                    .map_err(|error| invalid(format!("invalid 'content_base64': {error}")))?,
                None => required(args, &["content", "text"])?.as_bytes().to_vec(),
            };
            to_value(fs.write(path()?, &bytes)?)
        }
        "mkdir" => to_value(fs.mkdir(path()?, true)?),
        "delete" | "rm" => {
            fs.delete(path()?, flag(args, &["recursive"]))?;
            Ok(json!({ "deleted": true, "path": path()? }))
        }
        "move" | "mv" => to_value(fs.move_path(
            required(args, &["from", "path"])?,
            required(args, &["to", "dest"])?,
        )?),
        "zip" => to_value(fs.zip_dir(
            required(args, &["src_dir", "path"])?,
            required(args, &["dest_zip", "dest", "to"])?,
        )?),
        "unzip" => Ok(json!({
            "extracted": fs.unzip_archive(
                required(args, &["src_zip", "path"])?,
                required(args, &["dest_dir", "dest", "to"])?,
            )?,
        })),
        other => Err(unknown_action(
            "fs",
            other,
            "list, stat, read, write, mkdir, delete, move, zip, unzip, watch",
        )),
    }
}
