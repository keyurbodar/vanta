#![forbid(unsafe_code)]

pub mod capture;
pub mod control;
pub mod encoder;
pub mod hub;
pub mod input;
pub mod mock;
pub mod peer;
#[cfg(target_os = "linux")]
pub mod x11;

pub use capture::{CaptureBackend, CapturedFrame, PixelFormat, Rect};
pub use control::{AtomicControl, ControlPlane};
#[cfg(feature = "x264-encoder")]
pub use encoder::X264Encoder;
pub use encoder::{
    EncodedVideoPacket, H264Config, OpenH264Encoder, VideoCodec, VideoEncoder, contains_idr,
};
pub use hub::{
    CaptureLoop, FrameNotifier, HubConfig, StepOutcome, ViewerSession, WebRtcSessionHub,
    WebRtcStats,
};
pub use input::{InputBackend, KeyAction, KeyInput, MouseAction, MouseButton, MouseInput};
pub use input::{ViewerChannelMessage, ViewerInputEvent, modifiers};
pub use mock::{MockCaptureBackend, MockEncoder, MockInputBackend};
pub use peer::{DEFAULT_BIND_UDP_ADDR, PeerOutput, RtcPeer, Transmit, WebRtcConfig};
#[cfg(target_os = "linux")]
pub use x11::{X11Backend, X11Capture, X11Input};
