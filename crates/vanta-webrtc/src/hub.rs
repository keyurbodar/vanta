use crate::capture::CaptureBackend;
use crate::control::ControlPlane;
use crate::encoder::{EncodedVideoPacket, VideoCodec, VideoEncoder};
use crate::input::{InputBackend, ViewerChannelMessage, ViewerInputEvent};
use crate::peer::{DEFAULT_BIND_UDP_ADDR, WebRtcConfig};
use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use vanta_policy::{ViewerAccess, ViewerEffect, ViewerMessage, enforce_input_allowed};
use vanta_proto::{ControlMode, ErrorCode, VantaError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HubConfig {
    pub bind_udp_addr: Option<SocketAddr>,
}

impl HubConfig {
    pub fn resolved_bind_udp_addr(&self) -> SocketAddr {
        self.bind_udp_addr.unwrap_or(DEFAULT_BIND_UDP_ADDR)
    }

    pub fn webrtc_config(&self) -> WebRtcConfig {
        WebRtcConfig {
            bind_udp_addr: self.bind_udp_addr,
        }
    }
}

const MAX_QUEUED_FRAMES: usize = 8;

pub type FrameNotifier = Arc<dyn Fn() + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct WebRtcStats {
    pub viewer_count: usize,
    pub capture_active: bool,
    pub frames_captured: u64,

    pub frames_skipped_clean: u64,
    pub frames_encoded: u64,

    pub bytes_sent: u64,
    pub input_events_applied: u64,
    pub input_events_rejected_ro: u64,
}

#[derive(Default)]
struct Counters {
    captured: AtomicU64,
    skipped_clean: AtomicU64,
    encoded: AtomicU64,
    bytes_sent: AtomicU64,
    input_applied: AtomicU64,
    input_rejected_ro: AtomicU64,
}

#[derive(Debug, Clone)]
pub enum StepOutcome {
    Parked,

    Clean,
    Encoded(Arc<EncodedVideoPacket>),
}

struct Pipeline {
    capture: Box<dyn CaptureBackend>,
    encoder: Box<dyn VideoEncoder>,
    active: bool,
    keyframe_wanted: bool,
    mailboxes: Vec<Weak<Mailbox>>,
}

impl Pipeline {
    fn halt(&mut self) {
        self.capture.suspend();
        self.encoder.suspend();
        self.active = false;
    }
}

struct Shared {
    viewer_count: AtomicUsize,

    writable_viewer_count: AtomicUsize,
    counters: Counters,
    pipeline: Mutex<Pipeline>,

    wake: Condvar,
    input: Mutex<Box<dyn InputBackend>>,
    control: Arc<dyn ControlPlane>,
    codec: VideoCodec,
    config: HubConfig,
}

#[derive(Clone)]
pub struct WebRtcSessionHub(Arc<Shared>);

impl WebRtcSessionHub {
    pub fn new(
        capture: Box<dyn CaptureBackend>,
        encoder: Box<dyn VideoEncoder>,
        input: Box<dyn InputBackend>,
        control: Arc<dyn ControlPlane>,
    ) -> Self {
        Self::with_config(capture, encoder, input, control, HubConfig::default())
    }

    pub fn with_config(
        mut capture: Box<dyn CaptureBackend>,
        encoder: Box<dyn VideoEncoder>,
        input: Box<dyn InputBackend>,
        control: Arc<dyn ControlPlane>,
        config: HubConfig,
    ) -> Self {
        capture.suspend();
        Self(Arc::new(Shared {
            viewer_count: AtomicUsize::new(0),
            writable_viewer_count: AtomicUsize::new(0),
            counters: Counters::default(),
            codec: encoder.codec(),
            config,
            pipeline: Mutex::new(Pipeline {
                capture,
                encoder,
                active: false,
                keyframe_wanted: false,
                mailboxes: Vec::new(),
            }),
            wake: Condvar::new(),
            input: Mutex::new(input),
            control,
        }))
    }

    pub fn config(&self) -> HubConfig {
        self.0.config
    }

    pub fn bind_udp_addr(&self) -> SocketAddr {
        self.0.config.resolved_bind_udp_addr()
    }

    pub fn viewer_count(&self) -> usize {
        self.0.viewer_count.load(Ordering::Acquire)
    }

    pub fn codec(&self) -> VideoCodec {
        self.0.codec
    }

    pub fn stats(&self) -> WebRtcStats {
        let load = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        let counters = &self.0.counters;
        let viewer_count = self.viewer_count();
        WebRtcStats {
            viewer_count,
            capture_active: viewer_count > 0,
            frames_captured: load(&counters.captured),
            frames_skipped_clean: load(&counters.skipped_clean),
            frames_encoded: load(&counters.encoded),
            bytes_sent: load(&counters.bytes_sent),
            input_events_applied: load(&counters.input_applied),
            input_events_rejected_ro: load(&counters.input_rejected_ro),
        }
    }

    pub fn attach_viewer(
        &self,
        access: ViewerAccess,
        notifier: Option<FrameNotifier>,
    ) -> Result<ViewerSession, VantaError> {
        let mailbox = Arc::new(Mailbox {
            queue: Mutex::new(FrameQueue {
                frames: VecDeque::new(),
                awaiting_keyframe: true,
            }),
            notifier,
        });
        let mut pipeline = self.0.pipeline.lock();
        if !pipeline.active {
            if let Err(error) = pipeline.capture.resume() {
                pipeline.capture.suspend();
                return Err(error);
            }
            pipeline.active = true;
        }
        pipeline.keyframe_wanted = true;
        pipeline.mailboxes.push(Arc::downgrade(&mailbox));
        let is_writable =
            access.effective_mode(ControlMode::AgentActive) != ControlMode::ReadOnlyLocked;
        self.0.viewer_count.fetch_add(1, Ordering::AcqRel);
        if is_writable {
            self.0.writable_viewer_count.fetch_add(1, Ordering::AcqRel);
        }
        self.0.wake.notify_all();
        Ok(ViewerSession {
            hub: self.clone(),
            access,
            mailbox,
            may_hold_input: false,
            is_writable,
        })
    }

    pub fn lock_read_only(&self) {
        let mut input = self.0.input.lock();
        self.0.control.lock_read_only();
        let _ = input.release_all();
    }

    pub fn request_keyframe(&self) {
        self.0.pipeline.lock().keyframe_wanted = true;
    }

    pub fn step(&self) -> Result<StepOutcome, VantaError> {
        if self.viewer_count() == 0 {
            return Ok(StepOutcome::Parked);
        }
        self.step_locked(&mut self.0.pipeline.lock())
    }

    fn step_locked(&self, pipeline: &mut Pipeline) -> Result<StepOutcome, VantaError> {
        if !pipeline.active {
            return Ok(StepOutcome::Parked);
        }
        let counters = &self.0.counters;
        if pipeline.keyframe_wanted {
            pipeline.capture.refresh();
        }
        let Some(frame) = pipeline.capture.poll_dirty_frame()? else {
            counters.skipped_clean.fetch_add(1, Ordering::Relaxed);
            return Ok(StepOutcome::Clean);
        };
        counters.captured.fetch_add(1, Ordering::Relaxed);
        if pipeline.keyframe_wanted {
            pipeline.encoder.force_keyframe();
        }

        pipeline.keyframe_wanted = true;
        let packet = Arc::new(pipeline.encoder.encode_rgba(&frame)?);
        pipeline.keyframe_wanted = false;
        counters.encoded.fetch_add(1, Ordering::Relaxed);

        let mut overflowed = false;
        pipeline.mailboxes.retain(|mailbox| {
            let Some(mailbox) = mailbox.upgrade() else {
                return false;
            };
            overflowed |= mailbox.push(&packet);
            true
        });
        pipeline.keyframe_wanted = overflowed;
        Ok(StepOutcome::Encoded(packet))
    }

    pub fn spawn_capture_loop(
        &self,
        frame_interval: Duration,
        on_error: impl Fn(VantaError) + Send + 'static,
    ) -> Result<CaptureLoop, VantaError> {
        let hub = self.clone();
        let stop = Arc::new(AtomicUsize::new(0));
        let stopped = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("vanta-capture".into())
            .spawn(move || {
                let mut pipeline = hub.0.pipeline.lock();
                while stopped.load(Ordering::Acquire) == 0 {
                    if !pipeline.active {
                        hub.0.wake.wait(&mut pipeline);
                        continue;
                    }
                    let next_tick = Instant::now() + frame_interval;
                    if let Err(error) = hub.step_locked(&mut pipeline) {
                        on_error(error);
                    }

                    hub.0.wake.wait_until(&mut pipeline, next_tick);
                }
            })
            .map_err(|error| {
                VantaError::with_detail(
                    ErrorCode::Internal,
                    "cannot start the capture thread",
                    error.to_string(),
                )
            })?;
        Ok(CaptureLoop {
            hub: self.clone(),
            stop,
            thread: Some(thread),
        })
    }

    pub(crate) fn add_bytes_sent(&self, bytes: usize) {
        let counter = &self.0.counters.bytes_sent;
        counter.fetch_add(bytes as u64, Ordering::Relaxed);
    }
}

pub struct CaptureLoop {
    hub: WebRtcSessionHub,
    stop: Arc<AtomicUsize>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for CaptureLoop {
    fn drop(&mut self) {
        {
            let _pipeline = self.hub.0.pipeline.lock();
            self.stop.store(1, Ordering::Release);
            self.hub.0.wake.notify_all();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct FrameQueue {
    frames: VecDeque<Arc<EncodedVideoPacket>>,

    awaiting_keyframe: bool,
}

struct Mailbox {
    queue: Mutex<FrameQueue>,
    notifier: Option<FrameNotifier>,
}

impl Mailbox {
    fn push(&self, packet: &Arc<EncodedVideoPacket>) -> bool {
        {
            let mut queue = self.queue.lock();
            if packet.keyframe {
                queue.frames.clear();
                queue.awaiting_keyframe = false;
            } else if queue.awaiting_keyframe {
                return true;
            } else if queue.frames.len() >= MAX_QUEUED_FRAMES {
                queue.frames.clear();
                queue.awaiting_keyframe = true;
                return true;
            }
            queue.frames.push_back(Arc::clone(packet));
        }
        if let Some(notify) = &self.notifier {
            notify();
        }
        false
    }
}

pub struct ViewerSession {
    hub: WebRtcSessionHub,
    access: ViewerAccess,
    mailbox: Arc<Mailbox>,
    may_hold_input: bool,
    is_writable: bool,
}

impl ViewerSession {
    pub fn next_frame(&self) -> Option<Arc<EncodedVideoPacket>> {
        self.mailbox.queue.lock().frames.pop_front()
    }

    pub fn handle_input_message(&mut self, message: &[u8]) -> Result<(), VantaError> {
        let control = &self.hub.0.control;
        if let Err(error) = enforce_input_allowed(self.access.effective_mode(control.mode())) {
            return Err(self.refuse(error));
        }
        let event = match ViewerChannelMessage::parse(message)? {
            ViewerChannelMessage::ReleaseControl => {
                let mut input = self.hub.0.input.lock();
                if std::mem::take(&mut self.may_hold_input) {
                    let _ = input.release_all();
                }
                control.release_human_control();
                return Ok(());
            }
            ViewerChannelMessage::Mouse(mouse) => ViewerInputEvent::Mouse(mouse),
            ViewerChannelMessage::Key(key) => ViewerInputEvent::Key(key),
        };

        let mut input = self.hub.0.input.lock();
        let decision = self
            .access
            .handle(control.mode(), ViewerMessage::Input(event.kind()))
            .and_then(|effect| match effect {
                ViewerEffect::DeliverInput(_) => {
                    if event.is_active_takeover() {
                        control.acquire_human_control()
                    } else {
                        enforce_input_allowed(self.access.effective_mode(control.mode()))
                    }
                }
                _ => Err(VantaError::new(
                    ErrorCode::PolicyDenied,
                    "policy did not accept the input",
                )),
            });
        if let Err(error) = decision {
            drop(input);
            return Err(self.refuse(error));
        }

        if let Err(error) = enforce_input_allowed(self.access.effective_mode(control.mode())) {
            drop(input);
            return Err(self.refuse(error));
        }
        self.may_hold_input = true;
        input.apply_input(event)?;
        let counter = &self.hub.0.counters.input_applied;
        counter.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn refuse(&mut self, error: VantaError) -> VantaError {
        if error.code == ErrorCode::ReadOnlyViolation {
            let counter = &self.hub.0.counters.input_rejected_ro;
            counter.fetch_add(1, Ordering::Relaxed);
            self.release_held_input();
        }
        error
    }

    fn release_held_input(&mut self) {
        if std::mem::take(&mut self.may_hold_input) {
            let _ = self.hub.0.input.lock().release_all();
        }
    }
}

impl Drop for ViewerSession {
    fn drop(&mut self) {
        self.release_held_input();
        if self.is_writable
            && self
                .hub
                .0
                .writable_viewer_count
                .fetch_sub(1, Ordering::AcqRel)
                == 1
        {
            self.hub.0.control.release_human_control();
        }
        let mut pipeline = self.hub.0.pipeline.lock();
        if self.hub.0.viewer_count.fetch_sub(1, Ordering::AcqRel) == 1 {
            pipeline.halt();
        }
    }
}
