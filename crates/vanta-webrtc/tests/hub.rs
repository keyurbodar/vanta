use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use vanta_policy::ViewerAccess;
use vanta_proto::{ControlMode, ErrorCode};
use vanta_webrtc::{
    AtomicControl, ControlPlane, FrameNotifier, MockCaptureBackend, MockEncoder, MockInputBackend,
    StepOutcome, ViewerInputEvent, ViewerSession, WebRtcSessionHub,
};

const MOVE: &[u8] = br#"{"type":"mouse","event":"move","x":5,"y":6,"modifiers":0}"#;
const KEY: &[u8] = br#"{"type":"key","event":"down","key":"a","code":"KeyA","modifiers":0}"#;

struct Fixture {
    hub: WebRtcSessionHub,
    capture: MockCaptureBackend,
    encoder: MockEncoder,
    input: MockInputBackend,
    control: Arc<AtomicControl>,
}

impl Fixture {
    fn new(mode: ControlMode) -> Self {
        let capture = MockCaptureBackend::default();
        let encoder = MockEncoder::default();
        let input = MockInputBackend::default();
        let control = Arc::new(AtomicControl::new(mode));
        let hub = WebRtcSessionHub::new(
            Box::new(capture.clone()),
            Box::new(encoder.clone()),
            Box::new(input.clone()),
            control.clone(),
        );
        Self {
            hub,
            capture,
            encoder,
            input,
            control,
        }
    }

    fn attach(&self, read_only: bool) -> ViewerSession {
        self.hub
            .attach_viewer(ViewerAccess::from_link(read_only), None)
            .unwrap()
    }

    fn change_screen(&self) {
        self.capture.push_solid(16, 16, [1, 2, 3]);
    }

    fn step_encoded(&self) -> bool {
        self.change_screen();
        match self.hub.step().unwrap() {
            StepOutcome::Encoded(packet) => packet.keyframe,
            other => panic!("expected a frame, got {other:?}"),
        }
    }
}

#[test]
fn nothing_runs_without_viewers() {
    let f = Fixture::new(ControlMode::AgentActive);
    f.change_screen();
    for _ in 0..100 {
        assert!(matches!(f.hub.step(), Ok(StepOutcome::Parked)));
    }
    assert_eq!(f.hub.stats(), Default::default());
    assert_eq!((f.capture.polls(), f.encoder.encoded()), (0, 0));

    let first = f.attach(false);
    assert!(f.capture.is_running() && f.hub.stats().capture_active);
    assert!(f.step_encoded());
    let second = f.attach(true);
    drop(first);
    assert_eq!(f.hub.viewer_count(), 1);
    assert!(f.capture.is_running());

    drop(second);
    assert!(!f.capture.is_running());
    let halted = f.hub.stats();
    assert!(!halted.capture_active && halted.viewer_count == 0);
    let polls = f.capture.polls();
    f.change_screen();
    assert!(matches!(f.hub.step(), Ok(StepOutcome::Parked)));
    assert_eq!(f.hub.stats(), halted);
    assert_eq!(f.capture.polls(), polls);
}

#[test]
fn a_clean_screen_is_not_encoded() {
    let f = Fixture::new(ControlMode::AgentActive);
    let _viewer = f.attach(false);
    assert!(f.step_encoded());
    for _ in 0..5 {
        assert!(matches!(f.hub.step(), Ok(StepOutcome::Clean)));
    }
    let stats = f.hub.stats();
    assert_eq!(stats.frames_skipped_clean, 5);
    assert_eq!((stats.frames_captured, stats.frames_encoded), (1, 1));
    assert_eq!(f.encoder.encoded(), 1);
}

#[test]
fn a_late_viewer_gets_a_keyframe_from_a_static_screen() {
    let f = Fixture::new(ControlMode::AgentActive);
    let first = f.attach(false);
    assert!(f.step_encoded());
    assert!(!f.step_encoded());
    let second = f.attach(false);
    assert!(second.next_frame().is_none());
    assert!(matches!(f.hub.step(), Ok(StepOutcome::Encoded(_))));
    assert!(second.next_frame().unwrap().keyframe);

    assert!(first.next_frame().unwrap().keyframe);
    assert!(first.next_frame().is_none());
}

#[test]
fn a_slow_viewer_restarts_from_a_keyframe() {
    let f = Fixture::new(ControlMode::AgentActive);
    let slow = f.attach(false);
    assert!(f.step_encoded());
    while !f.step_encoded() {}
    assert!(slow.next_frame().unwrap().keyframe);
    assert!(slow.next_frame().is_none());
}

#[test]
fn an_encoder_failure_is_followed_by_a_keyframe() {
    let f = Fixture::new(ControlMode::AgentActive);
    let _viewer = f.attach(false);
    assert!(f.step_encoded());
    f.encoder.fail_next();
    f.change_screen();
    assert_eq!(f.hub.step().unwrap_err().code, ErrorCode::Internal);

    let Ok(StepOutcome::Encoded(packet)) = f.hub.step() else {
        panic!("the lost frame was not resent");
    };
    assert!(packet.keyframe);
}

#[test]
fn a_viewer_cannot_attach_to_a_dead_display() {
    let f = Fixture::new(ControlMode::AgentActive);
    f.capture.fail_resume(true);
    let attached = f.hub.attach_viewer(ViewerAccess::from_link(false), None);
    assert_eq!(attached.err().unwrap().code, ErrorCode::NotReady);
    assert_eq!(f.hub.viewer_count(), 0);
    f.capture.fail_resume(false);
    let _viewer = f.attach(false);
    assert!(f.step_encoded());
}

#[test]
fn read_only_input_never_reaches_the_backend() {
    for (mode, link_read_only) in [
        (ControlMode::AgentActive, true),
        (ControlMode::HumanControl, true),
        (ControlMode::ReadOnlyLocked, false),
        (ControlMode::ReadOnlyLocked, true),
    ] {
        let f = Fixture::new(mode);
        let mut viewer = f.attach(link_read_only);
        for message in [MOVE, KEY, b"garbage"] {
            let error = viewer.handle_input_message(message).unwrap_err();
            assert_eq!(error.code, ErrorCode::ReadOnlyViolation);
        }
        assert!(f.input.events().is_empty());
        let stats = f.hub.stats();
        assert_eq!(stats.input_events_rejected_ro, 3);
        assert_eq!(stats.input_events_applied, 0);
        assert_eq!(f.control.mode(), mode);
    }
}

#[test]
fn writable_input_is_delivered_and_takes_control() {
    for mode in [ControlMode::AgentActive, ControlMode::HumanControl] {
        let f = Fixture::new(mode);
        let mut viewer = f.attach(false);
        viewer.handle_input_message(MOVE).unwrap();
        viewer.handle_input_message(KEY).unwrap();
        let expected = [MOVE, KEY].map(|message| ViewerInputEvent::parse(message).unwrap());
        assert_eq!(f.input.events(), expected);
        assert_eq!(f.control.mode(), ControlMode::HumanControl);

        let error = viewer.handle_input_message(b"garbage").unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidArgument);
        let stats = f.hub.stats();
        assert_eq!(stats.input_events_applied, 2);
        assert_eq!(stats.input_events_rejected_ro, 0);
    }
}

#[test]
fn held_keys_are_released_on_lock_and_on_disconnect() {
    let f = Fixture::new(ControlMode::HumanControl);
    let mut viewer = f.attach(false);
    let mut leaving = f.attach(false);
    leaving.handle_input_message(KEY).unwrap();
    drop(leaving);
    assert_eq!(f.input.releases(), 1);

    viewer.handle_input_message(KEY).unwrap();
    f.control.lock_read_only();
    viewer.handle_input_message(KEY).unwrap_err();
    viewer.handle_input_message(KEY).unwrap_err();
    drop(viewer);
    assert_eq!(f.input.releases(), 2);
    assert_eq!(f.input.events().len(), 2);
}

#[test]
fn the_capture_thread_wakes_on_attach_and_parks_on_detach() {
    let f = Fixture::new(ControlMode::AgentActive);

    let slow_tick = Duration::from_secs(60);
    let capture_loop = f.hub.spawn_capture_loop(slow_tick, |_| {}).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(f.capture.polls(), 0);

    for _ in 0..3 {
        f.change_screen();
        let (sender, frames) = mpsc::channel();
        let notifier: FrameNotifier = Arc::new(move || {
            let _ = sender.send(());
        });
        let started = Instant::now();
        let viewer = f
            .hub
            .attach_viewer(ViewerAccess::from_link(false), Some(notifier))
            .unwrap();
        frames.recv_timeout(Duration::from_secs(5)).unwrap();
        let latency = started.elapsed();
        assert!(latency < Duration::from_millis(50), "took {latency:?}");
        assert!(viewer.next_frame().unwrap().keyframe);
        drop(viewer);
        let polls = f.capture.polls();
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(f.capture.polls(), polls);
    }
    drop(capture_loop);
}

#[test]
fn viewers_churning_against_a_running_loop_leave_it_parked() {
    let f = Fixture::new(ControlMode::AgentActive);
    let capture_loop = f
        .hub
        .spawn_capture_loop(Duration::from_micros(50), |error| panic!("{error}"))
        .unwrap();
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..200 {
                    let viewer = f.attach(false);
                    f.change_screen();
                    assert!(f.capture.is_running());
                    viewer.next_frame();
                }
            });
        }
    });
    assert_eq!(f.hub.viewer_count(), 0);
    assert!(!f.capture.is_running());
    let stats = f.hub.stats();
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(f.hub.stats(), stats);
    drop(capture_loop);
}

const CLICK: &[u8] =
    br#"{"type":"mouse","event":"down","x":12,"y":34,"button":"left","clicks":1,"modifiers":0}"#;
const RELEASE_CONTROL: &[u8] = br#"{"type":"release_control"}"#;

#[test]
fn passive_mouse_move_does_not_take_over_control() {
    let f = Fixture::new(ControlMode::AgentActive);
    let mut viewer = f.attach(false);

    viewer.handle_input_message(MOVE).unwrap();
    assert_eq!(f.control.mode(), ControlMode::AgentActive);
    assert_eq!(f.input.events().len(), 1);
}

#[test]
fn click_takes_over_and_last_writable_viewer_disconnect_releases_control() {
    let f = Fixture::new(ControlMode::AgentActive);
    let _ro_viewer = f.attach(true);
    let mut w1 = f.attach(false);
    let w2 = f.attach(false);

    w1.handle_input_message(CLICK).unwrap();
    assert_eq!(f.control.mode(), ControlMode::HumanControl);

    drop(w1);
    assert_eq!(f.control.mode(), ControlMode::HumanControl);

    drop(w2);
    assert_eq!(f.control.mode(), ControlMode::AgentActive);
    assert_eq!(f.hub.viewer_count(), 1);
}

#[test]
fn release_control_datachannel_message_hands_control_back_to_agent() {
    let f = Fixture::new(ControlMode::AgentActive);
    let mut viewer = f.attach(false);

    viewer.handle_input_message(CLICK).unwrap();
    assert_eq!(f.control.mode(), ControlMode::HumanControl);

    viewer.handle_input_message(RELEASE_CONTROL).unwrap();
    assert_eq!(f.control.mode(), ControlMode::AgentActive);
    assert_eq!(f.input.releases(), 1);
    assert_eq!(f.hub.stats().input_events_applied, 1);
}

#[test]
fn concurrent_lock_read_only_vs_input_burst_delivers_zero_inputs_after_lock() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use vanta_webrtc::InputBackend;

    struct LockCheckingInput {
        control: Arc<AtomicControl>,
        locked_returned: Arc<AtomicBool>,
        applied: Arc<AtomicUsize>,
        post_lock_violations: Arc<AtomicUsize>,
    }

    impl InputBackend for LockCheckingInput {
        fn apply_input(&mut self, _ev: ViewerInputEvent) -> Result<(), vanta_proto::VantaError> {
            if self.locked_returned.load(Ordering::Acquire)
                || self.control.mode() == ControlMode::ReadOnlyLocked
            {
                self.post_lock_violations.fetch_add(1, Ordering::SeqCst);
            }
            self.applied.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    let control = Arc::new(AtomicControl::new(ControlMode::AgentActive));
    let locked_returned = Arc::new(AtomicBool::new(false));
    let applied = Arc::new(AtomicUsize::new(0));
    let post_lock_violations = Arc::new(AtomicUsize::new(0));

    let hub = WebRtcSessionHub::new(
        Box::new(MockCaptureBackend::default()),
        Box::new(MockEncoder::default()),
        Box::new(LockCheckingInput {
            control: Arc::clone(&control),
            locked_returned: Arc::clone(&locked_returned),
            applied: Arc::clone(&applied),
            post_lock_violations: Arc::clone(&post_lock_violations),
        }),
        control.clone(),
    );

    let applied_at_lock = Arc::new(AtomicUsize::new(0));
    std::thread::scope(|scope| {
        for _ in 0..4 {
            let hub = hub.clone();
            scope.spawn(move || {
                let mut viewer = hub
                    .attach_viewer(ViewerAccess::from_link(false), None)
                    .unwrap();
                for _ in 0..500 {
                    let _ = viewer.handle_input_message(CLICK);
                }
            });
        }

        while applied.load(Ordering::Acquire) == 0 {
            std::thread::yield_now();
        }
        hub.lock_read_only();
        locked_returned.store(true, Ordering::Release);
        applied_at_lock.store(applied.load(Ordering::SeqCst), Ordering::SeqCst);
    });

    assert_eq!(control.mode(), ControlMode::ReadOnlyLocked);
    assert_eq!(post_lock_violations.load(Ordering::SeqCst), 0);
    assert_eq!(
        applied.load(Ordering::SeqCst),
        applied_at_lock.load(Ordering::SeqCst),
        "no inputs may execute after lock_read_only() returns"
    );
}
