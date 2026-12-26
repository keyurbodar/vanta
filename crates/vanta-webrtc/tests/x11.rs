#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use vanta_policy::ViewerAccess;
use vanta_proto::ControlMode;
use vanta_webrtc::{
    AtomicControl, CaptureBackend, CapturedFrame, FrameNotifier, InputBackend, OpenH264Encoder,
    Rect, ViewerInputEvent, WebRtcSessionHub, X11Backend,
};
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::randr::{ConnectionExt as _, Rotation};
use x11rb::protocol::xproto::{
    ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, Gcontext, InputFocus, Rectangle,
    Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

struct Xvfb {
    process: Child,
    display: String,
}

impl Xvfb {
    fn start() -> Option<Self> {
        let spawned = Command::new("Xvfb")
            .args(["-displayfd", "1", "-screen", "0", "640x480x24"])
            .args(["-nolisten", "tcp", "-noreset"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let Ok(mut process) = spawned else {
            eprintln!("skipped: Xvfb is not installed");
            return None;
        };
        let mut number = String::new();
        BufReader::new(process.stdout.take().unwrap())
            .read_line(&mut number)
            .unwrap();
        assert!(!number.is_empty(), "Xvfb did not start");
        Some(Self {
            process,
            display: format!(":{}", number.trim()),
        })
    }
}

impl Drop for Xvfb {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

struct App {
    conn: RustConnection,
    root: Window,
    window: Window,
    gc: Gcontext,
}

impl App {
    fn open(display: &str) -> Self {
        let (conn, screen) = x11rb::connect(Some(display)).unwrap();
        let screen = &conn.setup().roots[screen];
        let (root, visual) = (screen.root, screen.root_visual);
        let window = conn.generate_id().unwrap();
        let gc = conn.generate_id().unwrap();
        let events = EventMask::KEY_PRESS
            | EventMask::KEY_RELEASE
            | EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::EXPOSURE;
        let options = CreateWindowAux::new()
            .background_pixel(0x20_40_60)
            .event_mask(events);
        let class = WindowClass::INPUT_OUTPUT;
        conn.create_window(24, window, root, 0, 0, 640, 480, 0, class, visual, &options)
            .unwrap();
        conn.create_gc(gc, window, &CreateGCAux::new()).unwrap();
        conn.map_window(window).unwrap();
        conn.flush().unwrap();
        while !matches!(conn.wait_for_event().unwrap(), Event::Expose(_)) {}
        conn.set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        Self {
            conn,
            root,
            window,
            gc,
        }
    }

    fn fill(&self, color: u32, x: i16, y: i16, width: u16, height: u16) {
        let color = x11rb::protocol::xproto::ChangeGCAux::new().foreground(color);
        self.conn.change_gc(self.gc, &color).unwrap();
        let area = Rectangle {
            x,
            y,
            width,
            height,
        };
        self.conn
            .poly_fill_rectangle(self.window, self.gc, &[area])
            .unwrap()
            .check()
            .unwrap();
    }

    fn expect(&self, expected: &[&str]) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut settled = None;
        let mut seen: Vec<String> = Vec::new();
        while settled.is_none_or(|at| Instant::now() < at) && Instant::now() < deadline {
            while let Some(event) = self.conn.poll_for_event().unwrap() {
                seen.extend(self.describe(&event));

                seen.retain(|event| event != "70,80" || expected.contains(&"70,80"));
            }
            if seen.len() >= expected.len() && settled.is_none() {
                settled = Some(Instant::now() + Duration::from_millis(20));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(seen, expected);
    }

    fn describe(&self, event: &Event) -> Option<String> {
        Some(match event {
            Event::KeyPress(key) => format!("+{}", self.typed(key.detail, key.state.into())),
            Event::KeyRelease(key) => format!("-{}", self.typed(key.detail, 0)),
            Event::ButtonPress(button) => {
                format!("+b{}@{},{}", button.detail, button.event_x, button.event_y)
            }
            Event::ButtonRelease(button) => format!("-b{}", button.detail),
            Event::MotionNotify(motion) => format!("{},{}", motion.event_x, motion.event_y),
            _ => return None,
        })
    }

    fn typed(&self, keycode: u8, state: u16) -> String {
        let map = self.conn.get_keyboard_mapping(keycode, 1).unwrap();
        let map = map.reply().unwrap().keysyms;
        format!("{:x}", map[usize::from(state & 1)])
    }
}

fn pixel(frame: &CapturedFrame, x: usize, y: usize) -> [u8; 3] {
    let at = (y * frame.width as usize + x) * 4;
    [frame.data[at + 2], frame.data[at + 1], frame.data[at]]
}

fn next_frame(capture: &mut dyn CaptureBackend) -> CapturedFrame {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(frame) = capture.poll_dirty_frame().unwrap() {
            return frame;
        }
        assert!(Instant::now() < deadline, "no frame");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn captures_only_what_changed() {
    let Some(xvfb) = Xvfb::start() else { return };
    let app = App::open(&xvfb.display);
    let (mut capture, _) = X11Backend::connect(Some(&xvfb.display))
        .unwrap()
        .into_parts();
    assert!(
        capture.poll_dirty_frame().is_err(),
        "captured while suspended"
    );

    capture.resume().unwrap();
    assert!(capture.uses_shared_memory());
    let full = next_frame(&mut capture);
    assert_eq!((full.width, full.height), (640, 480));
    assert_eq!(pixel(&full, 320, 240), [0x20, 0x40, 0x60]);
    for _ in 0..20 {
        assert!(capture.poll_dirty_frame().unwrap().is_none());
    }

    app.fill(0xff_80_00, 100, 50, 30, 20);
    let changed = next_frame(&mut capture);
    let expected = Rect {
        x: 100,
        y: 50,
        width: 30,
        height: 20,
    };
    assert_eq!(changed.dirty, [expected]);
    assert_eq!(pixel(&changed, 100, 50), [0xff, 0x80, 0x00]);
    assert_eq!(pixel(&changed, 129, 69), [0xff, 0x80, 0x00]);
    assert_eq!(pixel(&changed, 130, 69), [0x20, 0x40, 0x60]);

    assert_eq!(pixel(&full, 100, 50), [0x20, 0x40, 0x60]);

    capture.refresh();
    let repeated = capture.poll_dirty_frame().unwrap().unwrap();
    assert!(repeated.dirty.is_empty());
    assert_eq!(repeated.data, changed.data);
    assert!(capture.poll_dirty_frame().unwrap().is_none());

    for column in 0..40 {
        app.fill(0x00_ff_00, column * 12, column * 10, 4, 4);
    }
    app.conn.get_input_focus().unwrap().reply().unwrap();
    std::thread::sleep(Duration::from_millis(50));
    let merged = next_frame(&mut capture);
    assert_eq!(merged.dirty.len(), 1);
    assert_eq!(pixel(&merged, 39 * 12, 39 * 10), [0x00, 0xff, 0x00]);

    capture.suspend();
    app.fill(0x00_00_ff, 0, 0, 640, 480);
    capture.resume().unwrap();
    let resumed = next_frame(&mut capture);
    assert_eq!(pixel(&resumed, 10, 400), [0x00, 0x00, 0xff]);
}

#[test]
fn follows_a_live_resize() {
    let Some(xvfb) = Xvfb::start() else { return };
    let app = App::open(&xvfb.display);
    let mut backend = X11Backend::connect(Some(&xvfb.display)).unwrap();
    backend.resume().unwrap();
    next_frame(&mut backend);

    let outputs = app.conn.randr_get_screen_resources(app.root).unwrap();
    for crtc in outputs.reply().unwrap().crtcs {
        app.conn
            .randr_set_crtc_config(crtc, 0, 0, 0, 0, 0, Rotation::ROTATE0, &[])
            .unwrap()
            .reply()
            .unwrap();
    }
    app.conn
        .randr_set_screen_size(app.root, 400, 300, 100, 75)
        .unwrap()
        .check()
        .unwrap();
    std::thread::sleep(Duration::from_millis(50));
    let resized = next_frame(&mut backend);
    assert_eq!((resized.width, resized.height), (400, 300));
    assert_eq!(resized.data.len(), 400 * 300 * 4);
    assert_eq!(pixel(&resized, 399, 299), [0x20, 0x40, 0x60]);
}

#[test]
fn injects_what_the_viewer_typed_and_clicked() {
    let Some(xvfb) = Xvfb::start() else { return };
    let app = App::open(&xvfb.display);
    let (_, mut input) = X11Backend::connect(Some(&xvfb.display))
        .unwrap()
        .into_parts();
    let mut send = |json: String| {
        input
            .apply_input(ViewerInputEvent::parse(json.as_bytes()).unwrap())
            .unwrap();
    };
    let mouse = |event: &str, extra: &str| {
        format!(r#"{{"type":"mouse","event":"{event}","x":70,"y":80{extra}}}"#)
    };
    let key = |event: &str, key: &str, code: &str, modifiers: u8| {
        format!(
            r#"{{"type":"key","event":"{event}","key":"{key}","code":"{code}","modifiers":{modifiers}}}"#
        )
    };

    send(mouse("move", ""));
    app.expect(&["70,80"]);
    send(mouse("down", r#","button":"right""#));
    send(mouse("up", r#","button":"right""#));
    app.expect(&["+b3@70,80", "-b3"]);
    send(mouse("wheel", r#","dx":0,"dy":200"#));
    app.expect(&["+b5@70,80", "-b5", "+b5@70,80", "-b5"]);

    send(key("down", "a", "KeyA", 0));
    send(key("down", "a", "KeyA", 0));
    send(key("up", "a", "KeyA", 0));
    app.expect(&["+61", "-61"]);

    send(key("down", "Shift", "ShiftLeft", 8));
    send(key("down", "A", "KeyA", 8));
    send(key("up", "Shift", "ShiftLeft", 0));
    send(key("up", "a", "KeyA", 0));
    app.expect(&["+ffe1", "+41", "-ffe1", "-61"]);

    send(key("down", "Shift", "ShiftLeft", 8));
    send(key("down", "/", "Digit7", 8));
    send(key("up", "/", "Digit7", 8));

    send(mouse("move", r#","modifiers":0"#));
    app.expect(&["+ffe1", "-ffe1", "+2f", "+ffe1", "-2f", "-ffe1"]);

    for (character, keysym) in [("€", "10020ac"), ("語", "1008a9e"), ("é", "e9")] {
        send(key("down", character, "KeyE", 0));
        send(key("up", character, "KeyE", 0));
        app.expect(&[&format!("+{keysym}"), &format!("-{keysym}")]);
    }

    send(key("down", "Control", "ControlLeft", 2));
    send(mouse("down", r#","button":"left","modifiers":2"#));
    app.expect(&["+ffe3", "+b1@70,80"]);
    input.release_all().unwrap();
    app.expect(&["-ffe3", "-b1"]);
}

#[test]
fn a_viewer_gets_the_first_frame_quickly() {
    let Some(xvfb) = Xvfb::start() else { return };
    let _app = App::open(&xvfb.display);
    let (capture, input) = X11Backend::connect(Some(&xvfb.display))
        .unwrap()
        .into_parts();
    let hub = WebRtcSessionHub::new(
        Box::new(capture),
        Box::new(OpenH264Encoder::default()),
        Box::new(input),
        Arc::new(AtomicControl::new(ControlMode::AgentActive)),
    );
    let _capture_loop = hub
        .spawn_capture_loop(Duration::from_millis(33), |error| panic!("{error}"))
        .unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(hub.stats(), Default::default());

    let (sender, frames) = mpsc::channel();
    let notifier: FrameNotifier = Arc::new(move || {
        let _ = sender.send(());
    });
    let started = Instant::now();
    let viewer = hub
        .attach_viewer(ViewerAccess::from_link(true), Some(notifier))
        .unwrap();
    let activated = started.elapsed();
    frames.recv_timeout(Duration::from_secs(5)).unwrap();
    let first_frame = started.elapsed();
    eprintln!("capture active after {activated:?}, first keyframe after {first_frame:?}");
    assert!(activated < Duration::from_millis(50), "took {activated:?}");
    let frame = viewer.next_frame().unwrap();
    assert!(frame.keyframe);
    assert_eq!((frame.width, frame.height), (640, 480));

    std::thread::sleep(Duration::from_millis(150));
    let idle = hub.stats();
    assert_eq!(idle.frames_encoded, 1);
    assert!(idle.frames_skipped_clean > 0);
}

#[test]
fn gate_3_viewer_attach_latency_and_zero_idle_capture() {
    let Some(xvfb) = Xvfb::start() else { return };
    let _app = App::open(&xvfb.display);
    let (capture, input) = X11Backend::connect(Some(&xvfb.display))
        .unwrap()
        .into_parts();
    let hub = WebRtcSessionHub::new(
        Box::new(capture),
        Box::new(OpenH264Encoder::default()),
        Box::new(input),
        Arc::new(AtomicControl::new(ControlMode::AgentActive)),
    );
    let _capture_loop = hub
        .spawn_capture_loop(Duration::from_millis(33), |error| panic!("{error}"))
        .unwrap();

    std::thread::sleep(Duration::from_millis(100));
    let initial = hub.stats();
    assert_eq!(initial.frames_captured, 0);
    assert_eq!(initial.frames_encoded, 0);

    const ITERATIONS: usize = 8;
    let mut attach_latencies = Vec::with_capacity(ITERATIONS);
    let mut first_frame_latencies = Vec::with_capacity(ITERATIONS);

    for _ in 0..ITERATIONS {
        let (sender, frames) = mpsc::channel();
        let notifier: FrameNotifier = Arc::new(move || {
            let _ = sender.send(());
        });
        let started = Instant::now();
        let viewer = hub
            .attach_viewer(ViewerAccess::from_link(true), Some(notifier))
            .unwrap();
        let attach_elapsed = started.elapsed();
        frames.recv_timeout(Duration::from_secs(5)).unwrap();
        let first_frame_elapsed = started.elapsed();
        let frame = viewer.next_frame().unwrap();
        assert!(frame.keyframe);
        assert_eq!((frame.width, frame.height), (640, 480));

        attach_latencies.push(attach_elapsed);
        first_frame_latencies.push(first_frame_elapsed);

        drop(viewer);

        std::thread::sleep(Duration::from_millis(50));
        let after_detach = hub.stats().frames_captured;
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            hub.stats().frames_captured,
            after_detach,
            "unwatched idle capture frames increased after viewer detach"
        );
    }

    attach_latencies.sort();
    first_frame_latencies.sort();
    let median_idx = ITERATIONS / 2;
    let p95_idx = ((ITERATIONS * 95) / 100).min(ITERATIONS - 1);
    let attach_median = attach_latencies[median_idx];
    let attach_p95 = attach_latencies[p95_idx];
    let frame_median = first_frame_latencies[median_idx];
    let frame_p95 = first_frame_latencies[p95_idx];

    eprintln!(
        "gate3 x11 viewer attach (n={ITERATIONS}): median={attach_median:?} p95={attach_p95:?}; \
         first keyframe: median={frame_median:?} p95={frame_p95:?}"
    );
    assert!(
        attach_p95 < Duration::from_millis(50),
        "p95 viewer attach latency {attach_p95:?} exceeded 50ms"
    );
    assert!(
        attach_median < Duration::from_millis(50),
        "median viewer attach latency {attach_median:?} exceeded 50ms"
    );
}
