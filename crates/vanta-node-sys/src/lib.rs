#![forbid(unsafe_code)]

pub mod control;
#[cfg(not(loom))]
pub mod fs;
#[cfg(not(loom))]
pub mod process;
#[cfg(not(loom))]
pub mod pty;
#[cfg(not(loom))]
pub mod recording;
#[cfg(not(loom))]
pub mod supervisor;

pub use control::{ControlGate, ControlSnapshot};
#[cfg(not(loom))]
pub use fs::{FsEntry, FsWatchEvent, FsWatcher, JailedFs};
#[cfg(not(loom))]
pub use process::{
    ExecOutput, MAX_FINISHED_PROCESSES, ProcessOutputChunk, ProcessRunner, ProcessSignal,
    SpawnedProcessInfo,
};
#[cfg(not(loom))]
pub use pty::{PtyManager, PtyOutput, PtySessionHandle, PtySize};
#[cfg(not(loom))]
pub use recording::{
    FfmpegBackend, MockRecorderBackend, RecorderBackend, RecorderHandle, RecordingArtifact,
    RecordingConfig, RecordingInfo, RecordingManager, RecordingState, VideoInputFormat,
    build_ffmpeg_args,
};
#[cfg(not(loom))]
pub use supervisor::{ChildSpec, ProcessState, ProcessStatus, ProcessSupervisor, RestartPolicy};
