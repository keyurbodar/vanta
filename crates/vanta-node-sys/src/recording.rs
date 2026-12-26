use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::process::{Child, Command};
use vanta_proto::{ErrorCode, VantaError};
use vanta_telemetry::{Category, Event, TelemetrySession};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum VideoInputFormat {
    #[default]
    X11Grab,
    RawVideo,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingConfig {
    pub output_path: PathBuf,
    pub display: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub crf: u8,
    pub input_format: VideoInputFormat,
    pub max_duration_secs: Option<u64>,
}

impl Default for RecordingConfig {
    fn default() -> Self {
        Self {
            output_path: PathBuf::from("recording.mp4"),
            display: ":99".to_string(),
            width: 1280,
            height: 720,
            fps: 30,
            crf: 23,
            input_format: VideoInputFormat::X11Grab,
            max_duration_secs: None,
        }
    }
}

pub fn build_ffmpeg_args(config: &RecordingConfig) -> Result<Vec<String>, VantaError> {
    if config.width == 0 || config.height == 0 {
        return Err(VantaError::new(
            ErrorCode::InvalidArgument,
            "recording width and height must be > 0",
        ));
    }
    if config.fps == 0 {
        return Err(VantaError::new(
            ErrorCode::InvalidArgument,
            "recording fps must be > 0",
        ));
    }
    if config.output_path.as_os_str().is_empty() {
        return Err(VantaError::new(
            ErrorCode::InvalidArgument,
            "recording output_path must not be empty",
        ));
    }
    if config.input_format == VideoInputFormat::X11Grab && config.display.trim().is_empty() {
        return Err(VantaError::new(
            ErrorCode::InvalidArgument,
            "recording display must not be empty for x11grab",
        ));
    }

    let size = format!("{}x{}", config.width, config.height);
    let fps = config.fps.to_string();
    let crf = config.crf.to_string();
    let mut args = vec!["-y".to_string()];

    match config.input_format {
        VideoInputFormat::X11Grab => {
            args.extend([
                "-f".to_string(),
                "x11grab".to_string(),
                "-framerate".to_string(),
                fps,
                "-video_size".to_string(),
                size,
                "-i".to_string(),
                config.display.clone(),
            ]);
        }
        VideoInputFormat::RawVideo => {
            args.extend([
                "-f".to_string(),
                "rawvideo".to_string(),
                "-pix_fmt".to_string(),
                "rgb24".to_string(),
                "-s".to_string(),
                size,
                "-r".to_string(),
                fps,
                "-i".to_string(),
                "pipe:0".to_string(),
            ]);
        }
    }

    args.extend([
        "-c:v".to_string(),
        "libx264".to_string(),
        "-preset".to_string(),
        "ultrafast".to_string(),
        "-tune".to_string(),
        "zerolatency".to_string(),
        "-crf".to_string(),
        crf,
        "-pix_fmt".to_string(),
        "yuv420p".to_string(),
        "-movflags".to_string(),
        "frag_keyframe+empty_moov+default_base_moof".to_string(),
        "-f".to_string(),
        "mp4".to_string(),
    ]);

    if let Some(secs) = config.max_duration_secs {
        args.extend(["-t".to_string(), secs.to_string()]);
    }

    args.push(config.output_path.to_string_lossy().into_owned());
    Ok(args)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecorderHandle {
    pub token: u64,
    pub output_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingArtifact {
    pub output_path: PathBuf,
    pub bytes_written: u64,
}

pub trait RecorderBackend: Send + Sync {
    fn start<'a>(
        &'a self,
        id: &'a str,
        config: &'a RecordingConfig,
    ) -> BoxFuture<'a, Result<RecorderHandle, VantaError>>;

    fn stop<'a>(
        &'a self,
        handle: RecorderHandle,
    ) -> BoxFuture<'a, Result<RecordingArtifact, VantaError>>;
}

pub struct FfmpegBackend {
    ffmpeg_binary: String,
    stop_timeout_ms: u64,
    next_token: AtomicU64,
    children: Mutex<BTreeMap<u64, Child>>,
}

impl Default for FfmpegBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl FfmpegBackend {
    pub fn new() -> Self {
        Self::with_binary("ffmpeg", 3_000)
    }

    pub fn with_binary(ffmpeg_binary: impl Into<String>, stop_timeout_ms: u64) -> Self {
        Self {
            ffmpeg_binary: ffmpeg_binary.into(),
            stop_timeout_ms: stop_timeout_ms.max(100),
            next_token: AtomicU64::new(1),
            children: Mutex::new(BTreeMap::new()),
        }
    }
}

impl RecorderBackend for FfmpegBackend {
    fn start<'a>(
        &'a self,
        _id: &'a str,
        config: &'a RecordingConfig,
    ) -> BoxFuture<'a, Result<RecorderHandle, VantaError>> {
        Box::pin(async move {
            let args = build_ffmpeg_args(config)?;
            let child = Command::new(&self.ffmpeg_binary)
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .map_err(|err| {
                    VantaError::new(
                        ErrorCode::Internal,
                        format!("failed to start ffmpeg '{}': {err}", self.ffmpeg_binary),
                    )
                })?;

            let token = self.next_token.fetch_add(1, Ordering::Relaxed);
            self.children.lock().insert(token, child);
            Ok(RecorderHandle {
                token,
                output_path: config.output_path.clone(),
            })
        })
    }

    fn stop<'a>(
        &'a self,
        handle: RecorderHandle,
    ) -> BoxFuture<'a, Result<RecordingArtifact, VantaError>> {
        Box::pin(async move {
            let child_opt = self.children.lock().remove(&handle.token);
            if let Some(mut child) = child_opt {
                #[cfg(unix)]
                if let Some(raw_pid) = child.id()
                    && let Ok(pid_i32) = i32::try_from(raw_pid)
                {
                    let _ = nix::sys::signal::kill(
                        nix::unistd::Pid::from_raw(pid_i32),
                        nix::sys::signal::Signal::SIGTERM,
                    );
                }

                let timeout = Duration::from_millis(self.stop_timeout_ms);
                if tokio::time::timeout(timeout, child.wait()).await.is_err() {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                }
            }

            let bytes_written = std::fs::metadata(&handle.output_path)
                .map(|m| m.len())
                .unwrap_or(0);
            Ok(RecordingArtifact {
                output_path: handle.output_path,
                bytes_written,
            })
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MockRecordingCall {
    pub id: String,
    pub args: Vec<String>,
    pub stopped: bool,
}

pub struct MockRecorderBackend {
    next_token: AtomicU64,
    synthetic_bytes: u64,
    calls: Mutex<BTreeMap<u64, MockRecordingCall>>,
}

impl Default for MockRecorderBackend {
    fn default() -> Self {
        Self::new(4096)
    }
}

impl MockRecorderBackend {
    pub fn new(synthetic_bytes: u64) -> Self {
        Self {
            next_token: AtomicU64::new(1),
            synthetic_bytes,
            calls: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn calls(&self) -> Vec<MockRecordingCall> {
        self.calls.lock().values().cloned().collect()
    }
}

impl RecorderBackend for MockRecorderBackend {
    fn start<'a>(
        &'a self,
        id: &'a str,
        config: &'a RecordingConfig,
    ) -> BoxFuture<'a, Result<RecorderHandle, VantaError>> {
        Box::pin(async move {
            let args = build_ffmpeg_args(config)?;
            let token = self.next_token.fetch_add(1, Ordering::Relaxed);
            self.calls.lock().insert(
                token,
                MockRecordingCall {
                    id: id.to_string(),
                    args,
                    stopped: false,
                },
            );
            Ok(RecorderHandle {
                token,
                output_path: config.output_path.clone(),
            })
        })
    }

    fn stop<'a>(
        &'a self,
        handle: RecorderHandle,
    ) -> BoxFuture<'a, Result<RecordingArtifact, VantaError>> {
        Box::pin(async move {
            let mut calls = self.calls.lock();
            if let Some(call) = calls.get_mut(&handle.token) {
                call.stopped = true;
            }
            Ok(RecordingArtifact {
                output_path: handle.output_path,
                bytes_written: self.synthetic_bytes,
            })
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingState {
    Recording,
    Stopped,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingInfo {
    pub id: String,
    pub state: RecordingState,
    pub config: RecordingConfig,
    pub started_at_ms: u64,
    pub stopped_at_ms: Option<u64>,
    pub bytes_written: u64,
}

struct ManagedRecording {
    info: RecordingInfo,
    handle: Option<RecorderHandle>,
}

pub struct RecordingManager {
    backend: Arc<dyn RecorderBackend>,
    recordings: Mutex<BTreeMap<String, ManagedRecording>>,
    telemetry: Option<Arc<TelemetrySession>>,
}

impl RecordingManager {
    pub fn new(backend: Arc<dyn RecorderBackend>) -> Self {
        Self {
            backend,
            recordings: Mutex::new(BTreeMap::new()),
            telemetry: None,
        }
    }

    pub fn with_ffmpeg() -> Self {
        Self::new(Arc::new(FfmpegBackend::new()))
    }

    pub fn with_telemetry(mut self, telemetry: Arc<TelemetrySession>) -> Self {
        self.telemetry = Some(telemetry);
        self
    }

    pub async fn start(
        &self,
        id: impl Into<String>,
        config: RecordingConfig,
    ) -> Result<RecordingInfo, VantaError> {
        let id = id.into();
        if id.trim().is_empty() {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "recording id must not be empty",
            ));
        }

        let _ = build_ffmpeg_args(&config)?;
        {
            let mut map = self.recordings.lock();
            if let Some(existing) = map.get(&id)
                && existing.info.state == RecordingState::Recording
            {
                return Err(VantaError::new(
                    ErrorCode::AlreadyExists,
                    format!("recording '{id}' is already active"),
                ));
            }
            let placeholder = RecordingInfo {
                id: id.clone(),
                state: RecordingState::Recording,
                config: config.clone(),
                started_at_ms: now_unix_ms(),
                stopped_at_ms: None,
                bytes_written: 0,
            };
            map.insert(
                id.clone(),
                ManagedRecording {
                    info: placeholder,
                    handle: None,
                },
            );
        }

        match self.backend.start(&id, &config).await {
            Ok(handle) => {
                let info = {
                    let mut map = self.recordings.lock();
                    if let Some(entry) = map.get_mut(&id) {
                        entry.handle = Some(handle);
                        entry.info.clone()
                    } else {
                        return Err(VantaError::new(
                            ErrorCode::Internal,
                            format!("recording '{id}' vanished during start"),
                        ));
                    }
                };
                self.emit(
                    "recording.started",
                    json!({ "id": info.id, "output_path": info.config.output_path }),
                );
                Ok(info)
            }
            Err(err) => {
                let mut map = self.recordings.lock();
                if let Some(entry) = map.get_mut(&id) {
                    entry.info.state = RecordingState::Failed;
                    entry.info.stopped_at_ms = Some(now_unix_ms());
                }
                Err(err)
            }
        }
    }

    pub async fn stop(&self, id: &str) -> Result<RecordingInfo, VantaError> {
        let handle = {
            let mut map = self.recordings.lock();
            let entry = map.get_mut(id).ok_or_else(|| {
                VantaError::new(ErrorCode::NotFound, format!("recording '{id}' not found"))
            })?;
            if entry.info.state != RecordingState::Recording {
                return Err(VantaError::new(
                    ErrorCode::InvalidArgument,
                    format!("recording '{id}' is not active"),
                ));
            }
            entry.handle.take().ok_or_else(|| {
                VantaError::new(
                    ErrorCode::NotReady,
                    format!("recording '{id}' is still starting"),
                )
            })?
        };

        let artifact = self.backend.stop(handle).await?;
        let info = {
            let mut map = self.recordings.lock();
            let entry = map.get_mut(id).ok_or_else(|| {
                VantaError::new(ErrorCode::NotFound, format!("recording '{id}' not found"))
            })?;
            entry.info.state = RecordingState::Stopped;
            entry.info.stopped_at_ms = Some(now_unix_ms());
            entry.info.bytes_written = artifact.bytes_written;
            entry.info.clone()
        };

        self.emit(
            "recording.stopped",
            json!({ "id": info.id, "bytes_written": info.bytes_written }),
        );
        Ok(info)
    }

    pub fn get(&self, id: &str) -> Result<RecordingInfo, VantaError> {
        let map = self.recordings.lock();
        map.get(id).map(|entry| entry.info.clone()).ok_or_else(|| {
            VantaError::new(ErrorCode::NotFound, format!("recording '{id}' not found"))
        })
    }

    pub fn list(&self) -> Vec<RecordingInfo> {
        let map = self.recordings.lock();
        map.values().map(|entry| entry.info.clone()).collect()
    }

    pub async fn stop_all(&self) -> Vec<RecordingInfo> {
        let active_ids: Vec<String> = {
            let map = self.recordings.lock();
            map.iter()
                .filter(|(_, entry)| entry.info.state == RecordingState::Recording)
                .map(|(id, _)| id.clone())
                .collect()
        };

        let mut stopped = Vec::with_capacity(active_ids.len());
        for id in active_ids {
            if let Ok(info) = self.stop(&id).await {
                stopped.push(info);
            }
        }
        stopped
    }

    fn emit(&self, name: &str, payload: serde_json::Value) {
        if let Some(telemetry) = &self.telemetry {
            telemetry.publish(Event::new(Category::System, name, payload));
        }
    }
}

fn now_unix_ms() -> u64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    u64::try_from(millis).unwrap_or(u64::MAX)
}
