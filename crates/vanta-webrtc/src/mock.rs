use crate::capture::{CaptureBackend, CapturedFrame, PixelFormat, Rect};
use crate::encoder::{EncodedVideoPacket, VideoCodec, VideoEncoder};
use crate::input::{InputBackend, ViewerInputEvent};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Instant;
use vanta_proto::{ErrorCode, VantaError};

#[derive(Clone, Default)]
pub struct MockCaptureBackend(Arc<Mutex<MockCaptureState>>);

#[derive(Default)]
struct MockCaptureState {
    pending: VecDeque<CapturedFrame>,
    current: Option<CapturedFrame>,
    refresh: bool,
    running: bool,
    polls: u64,
    fail_resume: bool,
}

impl MockCaptureBackend {
    pub fn push_solid(&self, width: u32, height: u32, rgb: [u8; 3]) {
        let [r, g, b] = rgb;
        let pixels = width as usize * height as usize;
        self.0.lock().pending.push_back(CapturedFrame {
            width,
            height,
            format: PixelFormat::Rgba,
            data: Arc::new([r, g, b, 255].repeat(pixels)),
            dirty: vec![Rect {
                x: 0,
                y: 0,
                width,
                height,
            }],
            captured_at: Instant::now(),
        });
    }

    pub fn is_running(&self) -> bool {
        self.0.lock().running
    }

    pub fn polls(&self) -> u64 {
        self.0.lock().polls
    }

    pub fn fail_resume(&self, fail: bool) {
        self.0.lock().fail_resume = fail;
    }
}

impl CaptureBackend for MockCaptureBackend {
    fn poll_dirty_frame(&mut self) -> Result<Option<CapturedFrame>, VantaError> {
        let mut state = self.0.lock();
        state.polls += 1;
        let refresh = std::mem::take(&mut state.refresh);
        if let Some(frame) = state.pending.pop_front() {
            state.current = Some(frame.clone());
            return Ok(Some(frame));
        }
        Ok(state
            .current
            .clone()
            .filter(|_| refresh)
            .map(|frame| CapturedFrame {
                dirty: Vec::new(),
                captured_at: Instant::now(),
                ..frame
            }))
    }

    fn resume(&mut self) -> Result<(), VantaError> {
        let mut state = self.0.lock();
        if state.fail_resume {
            return Err(VantaError::new(ErrorCode::NotReady, "mock display is down"));
        }
        state.running = true;
        state.refresh = true;
        Ok(())
    }

    fn suspend(&mut self) {
        self.0.lock().running = false;
    }

    fn refresh(&mut self) {
        self.0.lock().refresh = true;
    }
}

#[derive(Clone, Default)]
pub struct MockInputBackend(Arc<Mutex<(Vec<ViewerInputEvent>, usize)>>);

impl MockInputBackend {
    pub fn events(&self) -> Vec<ViewerInputEvent> {
        self.0.lock().0.clone()
    }

    pub fn releases(&self) -> usize {
        self.0.lock().1
    }
}

impl InputBackend for MockInputBackend {
    fn apply_input(&mut self, ev: ViewerInputEvent) -> Result<(), VantaError> {
        self.0.lock().0.push(ev);
        Ok(())
    }

    fn release_all(&mut self) -> Result<(), VantaError> {
        self.0.lock().1 += 1;
        Ok(())
    }
}

#[derive(Clone, Default)]
pub struct MockEncoder(Arc<Mutex<MockEncoderState>>);

#[derive(Default)]
struct MockEncoderState {
    encoded: u64,

    has_reference: bool,
    fail_next: bool,
}

impl MockEncoder {
    pub fn encoded(&self) -> u64 {
        self.0.lock().encoded
    }

    pub fn fail_next(&self) {
        self.0.lock().fail_next = true;
    }
}

impl VideoEncoder for MockEncoder {
    fn codec(&self) -> VideoCodec {
        VideoCodec::H264
    }

    fn encode_rgba(&mut self, frame: &CapturedFrame) -> Result<EncodedVideoPacket, VantaError> {
        let mut state = self.0.lock();
        if std::mem::take(&mut state.fail_next) {
            return Err(VantaError::new(ErrorCode::Internal, "mock encoder failure"));
        }
        state.encoded += 1;
        let keyframe = !std::mem::replace(&mut state.has_reference, true);
        Ok(EncodedVideoPacket {
            codec: VideoCodec::H264,
            keyframe,
            width: frame.width,
            height: frame.height,
            data: state.encoded.to_be_bytes().as_slice().into(),
            captured_at: frame.captured_at,
        })
    }

    fn force_keyframe(&mut self) {
        self.0.lock().has_reference = false;
    }

    fn suspend(&mut self) {
        self.0.lock().has_reference = false;
    }
}
