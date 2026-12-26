use std::sync::Arc;
use std::time::Instant;
use vanta_proto::VantaError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Rgba,

    Bgra,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,

    pub data: Arc<Vec<u8>>,

    pub dirty: Vec<Rect>,
    pub captured_at: Instant,
}

pub trait CaptureBackend: Send {
    fn poll_dirty_frame(&mut self) -> Result<Option<CapturedFrame>, VantaError>;

    fn resume(&mut self) -> Result<(), VantaError> {
        Ok(())
    }

    fn suspend(&mut self) {}

    fn refresh(&mut self) {}
}
