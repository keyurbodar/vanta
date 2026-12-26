#![forbid(unsafe_code)]

pub mod axtree_driver;
pub mod client;
pub mod mux_bridge;
pub mod screencast;

pub use axtree_driver::{
    AxTreeDriver, ClickResult, DEFAULT_DRIVER_TIMEOUT_MS, ResolvedTarget, SnapshotResult,
};
pub use client::{
    CdpClient, CdpClientConfig, CdpEventFrame, CdpTransport, DEFAULT_EVENT_CHANNEL_CAPACITY,
    DEFAULT_WRITE_QUEUE_CAPACITY, map_cdp_error,
};
pub use mux_bridge::{CdpMuxBridge, MuxClientHandle};
pub use screencast::{
    FrameMetadata, ScreencastFrame, ScreencastHub, ScreencastParams, ScreencastStats, ViewerAction,
    ViewerHandle, ViewerId, ViewerMessage,
};
