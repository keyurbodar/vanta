use crate::audio::capture_audio_blocking;
use crate::browser::{BrowserSessionManager, SessionView};
use crate::control_bridge::ViewerControl;
use crate::runtime::NodeRuntime;
use crate::session_controls::SessionControls;
use crate::x11_stream::{pack_h264_frame, parse_cdp_input_for_x11};
use axum::extract::ws::{Message, WebSocket};
use base64::Engine as _;
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, watch};
use vanta_cdp_io::{
    CdpEventFrame, FrameMetadata, ScreencastFrame, ScreencastHub, ScreencastStats, ViewerAction,
    ViewerHandle,
};
use vanta_cdp_wire::ControlLock;
use vanta_proto::{ControlMode, ErrorCode, RenderMode, VantaError};
use vanta_telemetry::{Category, Event};
use vanta_webrtc::x11::{X11Capture, X11Input};
use vanta_webrtc::{
    CaptureBackend, ControlPlane, H264Config, InputBackend, KeyAction, KeyInput, ViewerInputEvent,
    X264Encoder, modifiers,
};

const CDP_TIMEOUT_MS: u64 = 5_000;

const SESSION_POLL: Duration = Duration::from_millis(250);
const CAPTURE: &str =
    r#"{"format":"jpeg","quality":75,"maxWidth":1280,"maxHeight":720,"everyNthFrame":1}"#;

struct Cast {
    hub: ScreencastHub,

    latest: Mutex<Option<ScreencastFrame>>,
    control: ViewerControl,

    writable_viewers: AtomicUsize,

    read_only_locked: watch::Sender<bool>,

    h264_tx: broadcast::Sender<Bytes>,

    audio_tx: broadcast::Sender<Bytes>,

    ui_tx: broadcast::Sender<String>,

    h264_keyframe_req: Arc<AtomicBool>,
}

#[derive(Default)]
struct Casts {
    by_session: HashMap<String, Arc<Cast>>,

    ended: ScreencastStats,
}

pub struct Screencasts {
    controls: Arc<SessionControls>,
    casts: Mutex<Casts>,
}

struct Viewer {
    handle: Option<ViewerHandle>,
    screencasts: Arc<Screencasts>,
    cast: Arc<Cast>,
    read_only: bool,
}

impl Drop for Viewer {
    fn drop(&mut self) {
        let _casts = self.screencasts.casts.lock();
        self.handle = None;

        if !self.read_only && self.cast.writable_viewers.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.cast.control.release_human_control();
        }
    }
}

impl Screencasts {
    pub(crate) fn new(controls: Arc<SessionControls>) -> Self {
        Self {
            controls,
            casts: Mutex::default(),
        }
    }

    pub fn hub(&self, session_id: &str) -> Option<ScreencastHub> {
        let casts = self.casts.lock();
        casts
            .by_session
            .get(session_id)
            .map(|cast| cast.hub.clone())
    }

    pub fn viewer_count(&self) -> usize {
        self.stats().viewer_count
    }

    pub fn stats(&self) -> ScreencastStats {
        let casts = self.casts.lock();
        let live = casts.by_session.values().map(|cast| cast.hub.stats());
        live.fold(casts.ended, add_stats)
    }

    pub(crate) fn drop_writable_viewers(&self, session_id: &str) {
        let casts = self.casts.lock();
        if let Some(cast) = casts.by_session.get(session_id) {
            cast.read_only_locked.send_replace(true);
        }
    }

    pub fn publish_agent_cursor(&self, session_id: &str, x: f64, y: f64, action: &str) {
        let casts = self.casts.lock();
        if let Some(cast) = casts.by_session.get(session_id)
            && cast.ui_tx.receiver_count() > 0
        {
            let msg = json!({
                "type": "agent_cursor",
                "x": x,
                "y": y,
                "action": action,
            })
            .to_string();
            let _ = cast.ui_tx.send(msg);
        }
    }

    fn join(
        self: &Arc<Self>,
        browsers: &Arc<BrowserSessionManager>,
        session_id: &str,
        read_only: bool,
        x11_display: Option<String>,
    ) -> (Viewer, Option<ScreencastFrame>) {
        let mut casts = self.casts.lock();
        let cast = casts.by_session.get(session_id).cloned();
        let cast = cast.unwrap_or_else(|| {
            let control = self.controls.gate(session_id);
            let read_only_locked = watch::channel(control.is_read_only()).0;
            let (h264_tx, _) = broadcast::channel(64);
            let (audio_tx, _) = broadcast::channel(64);
            let (ui_tx, _) = broadcast::channel(32);
            let cast = Arc::new(Cast {
                hub: ScreencastHub::new(Arc::new(ControlLock::default())),
                latest: Mutex::default(),
                control: ViewerControl::new(control),
                writable_viewers: AtomicUsize::new(0),
                read_only_locked,
                h264_tx,
                audio_tx,
                ui_tx,
                h264_keyframe_req: Arc::new(AtomicBool::new(true)),
            });
            casts
                .by_session
                .insert(session_id.to_owned(), Arc::clone(&cast));

            let watched = cast.hub.subscribe_capture_state();
            tokio::spawn(forward(
                Arc::clone(self),
                Arc::clone(browsers),
                session_id.to_owned(),
                Arc::clone(&cast),
                watched,
                x11_display,
            ));
            cast
        });
        let shown = cast.latest.lock();
        let handle = cast.hub.register_viewer(read_only);
        if !read_only {
            cast.writable_viewers.fetch_add(1, Ordering::AcqRel);
        }
        let latest = shown.clone();
        drop(shown);
        let viewer = Viewer {
            handle: Some(handle),
            screencasts: Arc::clone(self),
            cast,
            read_only,
        };
        (viewer, latest)
    }

    fn retire(&self, session_id: &str, cast: &Cast) -> bool {
        let mut casts = self.casts.lock();
        if cast.hub.viewer_count() > 0 {
            return false;
        }
        casts.by_session.remove(session_id);
        casts.ended = add_stats(casts.ended, cast.hub.stats());
        true
    }
}

fn add_stats(a: ScreencastStats, b: ScreencastStats) -> ScreencastStats {
    ScreencastStats {
        viewer_count: a.viewer_count + b.viewer_count,
        frames_published: a.frames_published + b.frames_published,
        frames_delivered: a.frames_delivered + b.frames_delivered,
        frames_dropped_backpressure: a.frames_dropped_backpressure + b.frames_dropped_backpressure,
        frames_ignored_unwatched: a.frames_ignored_unwatched + b.frames_ignored_unwatched,
        rejected_readonly_inputs: a.rejected_readonly_inputs + b.rejected_readonly_inputs,
    }
}

async fn forward(
    screencasts: Arc<Screencasts>,
    browsers: Arc<BrowserSessionManager>,
    session_id: String,
    cast: Arc<Cast>,
    mut watched: watch::Receiver<bool>,
    x11_display: Option<String>,
) {
    loop {
        if let Some(display) = x11_display.clone() {
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop_video = Arc::clone(&stop);
            let stop_audio = Arc::clone(&stop);
            let cast_worker = Arc::clone(&cast);
            let audio_tx = cast.audio_tx.clone();
            let video_handle = tokio::task::spawn_blocking(move || {
                capture_x11_blocking(&display, &cast_worker, &stop_video);
            });
            let audio_handle = tokio::task::spawn_blocking(move || {
                capture_audio_blocking(audio_tx, &stop_audio);
            });
            let _ = watched.wait_for(|watched| !watched).await;
            stop.store(true, Ordering::Release);
            let _ = video_handle.await;
            let _ = audio_handle.await;
            if screencasts.retire(&session_id, &cast) {
                return;
            }
            continue;
        }
        tokio::select! {
            _ = watched.wait_for(|watched| !watched) => {}
            () = async {
                loop {
                    if let Some(view) = browsers.view(&session_id) {

                        capture(&view, &cast).await;
                    } else {
                        *cast.latest.lock() = None;
                        tokio::time::sleep(SESSION_POLL).await;
                    }
                }
            } => {}
        }

        if let Some(view) = browsers.view(&session_id) {
            let tab = view.active_tab.borrow().clone();
            let _ = call(&view, tab.as_deref(), "Page.stopScreencast", "{}").await;
        }
        if screencasts.retire(&session_id, &cast) {
            return;
        }
    }
}

fn capture_x11_blocking(display: &str, cast: &Cast, stop: &AtomicBool) {
    let Ok(mut cap) = X11Capture::connect(Some(display)) else {
        return;
    };
    let mut encoder = X264Encoder::new(H264Config {
        bitrate_bps: 3_000_000,
        max_fps: 60.0,
    });
    let _ = cap.resume();
    let started = Instant::now();

    let frame_interval = Duration::from_micros(16_667);
    let min_kf_gap = Duration::from_secs(2);
    let mut last_kf: Option<Instant> = None;
    let mut next_tick = Instant::now();

    while !stop.load(Ordering::Acquire) {
        let req_kf = cast.h264_keyframe_req.swap(false, Ordering::AcqRel);
        if req_kf && last_kf.is_none_or(|t| t.elapsed() >= min_kf_gap) {
            encoder.force_keyframe();
            cap.refresh();
            last_kf = Some(Instant::now());
        }
        if let Ok(Some(frame)) = cap.poll_dirty_frame()
            && let Ok(packet) = encoder.encode_rgba(&frame)
        {
            if packet.keyframe {
                last_kf = Some(Instant::now());
            }
            let ts_ms = u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX);
            let wire = pack_h264_frame(&packet, ts_ms);
            let _ = cast.h264_tx.send(wire);
        }
        next_tick += frame_interval;
        let now = Instant::now();
        if next_tick > now {
            std::thread::sleep(next_tick - now);
        } else if now.duration_since(next_tick) > frame_interval * 2 {
            next_tick = now;
        }
    }
    encoder.suspend();
    cap.suspend();
}

async fn call(
    view: &SessionView,
    tab: Option<&str>,
    method: &str,
    params: &str,
) -> Result<String, VantaError> {
    view.transport
        .call(method, Some(params), tab, CDP_TIMEOUT_MS)
        .await
}

async fn capture(view: &SessionView, cast: &Cast) {
    let mut events = view.transport.subscribe_events();
    let mut active_tab = view.active_tab.clone();
    let tab = active_tab.borrow_and_update().clone();
    if call(view, tab.as_deref(), "Page.startScreencast", CAPTURE)
        .await
        .is_err()
    {
        tokio::time::sleep(SESSION_POLL).await;
        return;
    }
    loop {
        let event = tokio::select! {
            changed = active_tab.changed() => {
                if changed.is_ok() {
                    let _ = call(view, tab.as_deref(), "Page.stopScreencast", "{}").await;
                }
                return;
            }
            event = events.recv() => match event {
                Ok(event) => event,
                Err(RecvError::Lagged(_)) => {

                    let _ = call(view, tab.as_deref(), "Page.stopScreencast", "{}").await;
                    return;
                }
                Err(RecvError::Closed) => {
                    tokio::time::sleep(SESSION_POLL).await;
                    return;
                }
            },
        };
        if event.method != "Page.screencastFrame" || event.session_id != tab {
            continue;
        }
        let Some((data, metadata, ack)) = parse_frame(&event) else {
            continue;
        };
        {
            let mut latest = cast.latest.lock();
            let seq = cast.hub.publish_frame(data.clone(), metadata.clone());
            if seq != 0 {
                *latest = Some(ScreencastFrame {
                    seq,
                    data,
                    metadata,
                });
            }
        }
        let ack = json!({ "sessionId": ack }).to_string();
        let _ = call(view, tab.as_deref(), "Page.screencastFrameAck", &ack).await;
    }
}

fn parse_frame(event: &CdpEventFrame) -> Option<(String, FrameMetadata, i64)> {
    let mut params: Value = serde_json::from_str(event.params.as_deref()?).ok()?;
    let Value::String(data) = params["data"].take() else {
        return None;
    };
    let meta = &params["metadata"];
    let size = |name: &str, default| {
        meta[name]
            .as_f64()
            .map_or(default, |size| size.round() as u32)
    };
    let metadata = FrameMetadata {
        page_scale_factor: meta["pageScaleFactor"].as_f64().unwrap_or(1.0),
        offset_top: meta["offsetTop"].as_f64().unwrap_or(0.0),
        scroll_offset_x: meta["scrollOffsetX"].as_f64().unwrap_or(0.0),
        scroll_offset_y: meta["scrollOffsetY"].as_f64().unwrap_or(0.0),
        timestamp: meta["timestamp"].as_f64(),
        ..FrameMetadata::new(size("deviceWidth", 1280), size("deviceHeight", 720))
    };
    Some((data, metadata, params["sessionId"].as_i64()?))
}

pub async fn serve_stream_socket(
    runtime: NodeRuntime,
    session_id: String,
    socket: WebSocket,
    read_only: bool,
) {
    let session_id = runtime.canonical_session_id(&session_id);
    let x11_display = if runtime.config().render_mode == RenderMode::Headful {
        runtime.config().display.clone()
    } else {
        None
    };
    let x11_input = x11_display
        .as_deref()
        .and_then(|d| X11Input::connect(Some(d)).ok())
        .map(|input| Arc::new(Mutex::new(input)));
    let x11_display_for_clip = x11_display.clone();
    let (viewer, latest) =
        runtime
            .screencasts()
            .join(runtime.browsers(), &session_id, read_only, x11_display);
    let Some(handle) = &viewer.handle else {
        return;
    };
    let (mut ws_tx, mut ws_rx) = socket.split();

    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<Message>(16);
    let writer_task = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if ws_tx.send(msg).await.is_err() {
                break;
            }
        }
    });

    runtime.telemetry().publish(Event::new(
        Category::Cdp,
        "screencast.viewer_connected",
        json!({
            "session_id": session_id,
            "viewer_id": handle.id(),
            "read_only": read_only,
        }),
    ));

    let mut h264_rx = if x11_input.is_some() {
        viewer.cast.h264_keyframe_req.store(true, Ordering::Release);
        Some(viewer.cast.h264_tx.subscribe())
    } else {
        None
    };
    let mut audio_rx = if x11_input.is_some() {
        Some(viewer.cast.audio_tx.subscribe())
    } else {
        None
    };
    let mut ui_rx = viewer.cast.ui_tx.subscribe();

    if h264_rx.is_none()
        && let Some(Ok(wire)) = latest.map(|frame| frame.to_wire_json())
        && out_tx.send(Message::Text(wire.into())).await.is_err()
    {
        writer_task.abort();
        return;
    }

    let mut locked = viewer.cast.read_only_locked.subscribe();
    let mut stats_tick = tokio::time::interval(Duration::from_secs(1));
    stats_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut prev_cpu = read_process_cpu_jiffies();
    let mut prev_wall = Instant::now();

    loop {
        tokio::select! {
            () = async { drop(locked.wait_for(|locked| *locked).await) }, if !read_only => break,
            _ = stats_tick.tick() => {
                let now_cpu = read_process_cpu_jiffies();
                let dt_s = prev_wall.elapsed().as_secs_f64().max(0.001);
                let cpu_pct = (((now_cpu.saturating_sub(prev_cpu)) as f64 / 100.0) / dt_s * 100.0)
                    .clamp(0.0, 1600.0);
                prev_cpu = now_cpu;
                prev_wall = Instant::now();
                let profiles = runtime
                    .config()
                    .profile_root
                    .as_deref()
                    .map(list_profile_names)
                    .unwrap_or_default();
                let stats_msg = json!({
                    "type": "stats",
                    "node": runtime.config().node_name,
                    "zone": runtime.config().zone,
                    "session": session_id,
                    "control_mode": format!("{:?}", viewer.cast.control.mode()),
                    "read_only": read_only || viewer.cast.control.mode() == ControlMode::ReadOnlyLocked,
                    "rss_mb": process_rss_mb(),
                    "cpu_pct": (cpu_pct * 10.0).round() / 10.0,
                    "profiles": profiles,
                })
                .to_string();
                if matches!(out_tx.try_send(Message::Text(stats_msg.into())), Err(tokio::sync::mpsc::error::TrySendError::Closed(_))) {
                    break;
                }
            }
            packet = async {
                match &mut h264_rx {
                    Some(rx) => Some(rx.recv().await),
                    None => std::future::pending().await,
                }
            }, if h264_rx.is_some() => {
                match packet {
                    Some(Ok(bytes)) => {
                        match out_tx.try_send(Message::Binary(bytes)) {
                            Ok(()) => {}
                            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {

                            }
                            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => break,
                        }
                    }
                    Some(Err(RecvError::Lagged(_))) => {
                        viewer.cast.h264_keyframe_req.store(true, Ordering::Release);
                    }
                    Some(Err(RecvError::Closed)) | None => break,
                }
            }
            audio = async {
                match &mut audio_rx {
                    Some(rx) => Some(rx.recv().await),
                    None => std::future::pending().await,
                }
            }, if audio_rx.is_some() => {
                match audio {
                    Some(Ok(bytes)) => {
                        if matches!(out_tx.try_send(Message::Binary(bytes)), Err(tokio::sync::mpsc::error::TrySendError::Closed(_))) {
                            break;
                        }
                    }
                    Some(Err(RecvError::Lagged(_))) => {}
                    Some(Err(RecvError::Closed)) | None => audio_rx = None,
                }
            }
            ui_msg = ui_rx.recv() => {
                if let Ok(text) = ui_msg
                    && matches!(out_tx.try_send(Message::Text(text.into())), Err(tokio::sync::mpsc::error::TrySendError::Closed(_)))
                {
                    break;
                }
            }
            frame = handle.next_frame(), if h264_rx.is_none() => {
                let Ok(wire) = frame.to_wire_json() else {
                    break;
                };
                if out_tx.send(Message::Text(wire.into())).await.is_err() {
                    break;
                }
            }
            incoming = ws_rx.next() => {
                let raw_text = match incoming {
                    Some(Ok(Message::Text(text))) => text.to_string(),
                    Some(Ok(Message::Binary(bin))) => {
                        match String::from_utf8(bin.to_vec()) {
                            Ok(s) => s,
                            Err(_) => continue,
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if matches!(out_tx.try_send(Message::Pong(payload)), Err(tokio::sync::mpsc::error::TrySendError::Closed(_))) {
                            break;
                        }
                        continue;
                    }
                    Some(Ok(Message::Pong(_))) => continue,
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                };

                if raw_text.contains(r#""type":"keyframe""#) {
                    viewer.cast.h264_keyframe_req.store(true, Ordering::Release);
                    continue;
                }

                if raw_text.contains(r#""type":"ping""#) {
                    if let Ok(val) = serde_json::from_str::<Value>(&raw_text) {
                        let pong = json!({ "type": "pong", "t": val["t"] }).to_string();
                        if matches!(out_tx.try_send(Message::Text(pong.into())), Err(tokio::sync::mpsc::error::TrySendError::Closed(_))) {
                            break;
                        }
                    }
                    continue;
                }

                if raw_text.contains(r#""type":"release_keys""#) {
                    if let Some(x11) = &x11_input {
                        let x11 = Arc::clone(x11);
                        let _ = tokio::task::spawn_blocking(move || {
                            let _ = x11.lock().release_all();
                        })
                        .await;
                    }
                    continue;
                }

                if raw_text.contains(r#""type":"control""#) {
                    if read_only || viewer.cast.control.mode() == ControlMode::ReadOnlyLocked {
                        let err = VantaError::new(
                            ErrorCode::ReadOnlyViolation,
                            "read-only viewer cannot change control mode",
                        );
                        if send_refusal_chan(&out_tx, &err).await.is_err() {
                            break;
                        }
                        continue;
                    }
                    if let Ok(val) = serde_json::from_str::<Value>(&raw_text) {
                        match val["action"].as_str() {
                            Some("takeover") => {
                                if let Err(err) = viewer.cast.control.take_over().await
                                    && send_refusal_chan(&out_tx, &err).await.is_err()
                                {
                                    break;
                                }
                            }
                            Some("release") => {
                                viewer.cast.control.release_human_control();
                            }
                            _ => {}
                        }
                    }
                    continue;
                }

                if raw_text.contains(r#""type":"copy""#) {
                    if let Some(x11) = &x11_input {
                        let x11 = Arc::clone(x11);
                        let disp = x11_display_for_clip.clone();
                        let copied = tokio::task::spawn_blocking(move || {
                            {
                                let mut guard = x11.lock();
                                let _ = guard.release_all();
                                let ctrl_down = ViewerInputEvent::Key(KeyInput {
                                    event: KeyAction::Down,
                                    key: "Control".to_owned(),
                                    code: "ControlLeft".to_owned(),
                                    text: String::new(),
                                    modifiers: modifiers::CTRL,
                                });
                                let c_down = ViewerInputEvent::Key(KeyInput {
                                    event: KeyAction::Down,
                                    key: "c".to_owned(),
                                    code: "KeyC".to_owned(),
                                    text: "c".to_owned(),
                                    modifiers: modifiers::CTRL,
                                });
                                let c_up = ViewerInputEvent::Key(KeyInput {
                                    event: KeyAction::Up,
                                    key: "c".to_owned(),
                                    code: "KeyC".to_owned(),
                                    text: String::new(),
                                    modifiers: modifiers::CTRL,
                                });
                                let ctrl_up = ViewerInputEvent::Key(KeyInput {
                                    event: KeyAction::Up,
                                    key: "Control".to_owned(),
                                    code: "ControlLeft".to_owned(),
                                    text: String::new(),
                                    modifiers: 0,
                                });
                                let _ = guard.apply_input(ctrl_down);
                                let _ = guard.apply_input(c_down);
                                let _ = guard.apply_input(c_up);
                                let _ = guard.apply_input(ctrl_up);
                            }
                            std::thread::sleep(Duration::from_millis(45));
                            let mut cmd = Command::new("xclip");
                            cmd.args(["-o", "-selection", "clipboard"])
                                .stdin(Stdio::null())
                                .stderr(Stdio::null());
                            if let Some(d) = disp {
                                cmd.env("DISPLAY", d);
                            }
                            cmd.output()
                                .ok()
                                .filter(|o| o.status.success())
                                .and_then(|o| String::from_utf8(o.stdout).ok())
                        })
                        .await
                        .ok()
                        .flatten();
                        if let Some(text) = copied {
                            let msg = json!({ "type": "clipboard", "text": text }).to_string();
                            if out_tx.send(Message::Text(msg.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    continue;
                }

                if raw_text.contains(r#""type":"upload_file""#) {
                    if read_only || viewer.cast.control.mode() == ControlMode::ReadOnlyLocked {
                        let err = VantaError::new(
                            ErrorCode::ReadOnlyViolation,
                            "read-only viewer cannot upload files",
                        );
                        if send_refusal_chan(&out_tx, &err).await.is_err() {
                            break;
                        }
                        continue;
                    }
                    if let Err(error) = viewer.cast.control.take_over().await {
                        if send_refusal_chan(&out_tx, &error).await.is_err() {
                            break;
                        }
                        continue;
                    }
                    if let Ok(val) = serde_json::from_str::<Value>(&raw_text)
                        && let (Some(raw_name), Some(b64)) =
                            (val["name"].as_str(), val["data_b64"].as_str())
                        && b64.len() <= 14_000_000
                        && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64)
                        && bytes.len() <= 10 * 1024 * 1024
                    {
                        let safe_name: String = raw_name
                            .chars()
                            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
                            .take(120)
                            .collect();
                        let safe_name = if safe_name.is_empty() || safe_name.starts_with('.') {
                            "upload.bin".to_owned()
                        } else {
                            safe_name
                        };
                        let rel = format!("uploads/{safe_name}");
                        let fs_root = runtime.config().jail_root.clone();
                        let full_path = fs_root.join(&rel);
                        let wrote = tokio::task::spawn_blocking(move || {
                            if let Some(parent) = full_path.parent() {
                                let _ = std::fs::create_dir_all(parent);
                            }
                            std::fs::write(&full_path, &bytes).map(|()| full_path)
                        })
                        .await
                        .ok()
                        .and_then(Result::ok);

                        if let Some(host_path) = wrote {
                            let mut attached = false;
                            if let Some(view) = runtime.browsers().view(&session_id) {
                                let tab = view.active_tab.borrow().clone();
                                if let Ok(doc) = call(&view, tab.as_deref(), "DOM.getDocument", r#"{"depth":1}"#).await
                                    && let Ok(doc_val) = serde_json::from_str::<Value>(&doc)
                                    && let Some(root_id) = doc_val["root"]["nodeId"].as_i64()
                                {
                                    let q_params = json!({
                                        "nodeId": root_id,
                                        "selector": "input[type='file']"
                                    })
                                    .to_string();
                                    if let Ok(q_res) = call(&view, tab.as_deref(), "DOM.querySelector", &q_params).await
                                        && let Ok(q_val) = serde_json::from_str::<Value>(&q_res)
                                        && let Some(node_id) = q_val["nodeId"].as_i64()
                                        && node_id > 0
                                    {
                                        let set_params = json!({
                                            "nodeId": node_id,
                                            "files": [host_path.to_string_lossy()]
                                        })
                                        .to_string();
                                        attached = call(&view, tab.as_deref(), "DOM.setFileInputFiles", &set_params)
                                            .await
                                            .is_ok();
                                    }
                                }
                            }
                            let reply = json!({
                                "type": "upload_ok",
                                "name": safe_name,
                                "path": format!("/{rel}"),
                                "attached": attached,
                            })
                            .to_string();
                            if out_tx.send(Message::Text(reply.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    continue;
                }

                if raw_text.contains(r#""type":"paste""#) {
                    if read_only || viewer.cast.control.mode() == ControlMode::ReadOnlyLocked {
                        let err = VantaError::new(
                            ErrorCode::ReadOnlyViolation,
                            "read-only viewer cannot paste text",
                        );
                        if send_refusal_chan(&out_tx, &err).await.is_err() {
                            break;
                        }
                        continue;
                    }
                    if let Err(error) = viewer.cast.control.take_over().await {
                        if send_refusal_chan(&out_tx, &error).await.is_err() {
                            break;
                        }
                        continue;
                    }
                    if let Ok(val) = serde_json::from_str::<Value>(&raw_text)
                        && let Some(text) = val["text"].as_str()
                    {
                        let clipped: String = text.chars().take(4_096).collect();
                        if let Some(x11) = &x11_input {
                            let x11 = Arc::clone(x11);
                            let _ = tokio::task::spawn_blocking(move || {
                                let mut guard = x11.lock();
                                for ch in clipped.chars() {
                                    let key = match ch {
                                        '\n' | '\r' => "Enter".to_owned(),
                                        '\t' => "Tab".to_owned(),
                                        c if !c.is_control() => c.to_string(),
                                        _ => continue,
                                    };
                                    let text_val = if key.chars().count() == 1 {
                                        key.clone()
                                    } else {
                                        String::new()
                                    };
                                    let down = ViewerInputEvent::Key(KeyInput {
                                        event: KeyAction::Down,
                                        key: key.clone(),
                                        code: String::new(),
                                        text: text_val,
                                        modifiers: 0,
                                    });
                                    let up = ViewerInputEvent::Key(KeyInput {
                                        event: KeyAction::Up,
                                        key,
                                        code: String::new(),
                                        text: String::new(),
                                        modifiers: 0,
                                    });
                                    let _ = guard.apply_input(down);
                                    let _ = guard.apply_input(up);
                                }
                            })
                            .await;
                        } else if let Some(view) = runtime.browsers().view(&session_id) {
                            let tab = view.active_tab.borrow().clone();
                            let params = json!({ "text": clipped }).to_string();
                            let _ = call(&view, tab.as_deref(), "Input.insertText", &params).await;
                        }
                    }
                    continue;
                }

                if viewer.cast.control.mode() == ControlMode::ReadOnlyLocked {
                    viewer.cast.hub.control().set(ControlMode::ReadOnlyLocked);
                }
                match handle.handle_message(&raw_text) {
                    Ok(ViewerAction::Acked { .. }) => {}
                    Ok(ViewerAction::DispatchCdp { method, params_json }) => {

                        let is_passive_move = method == "Input.dispatchMouseEvent"
                            && params_json.contains(r#""type":"mouseMoved""#);
                        if !is_passive_move
                            && let Err(error) = viewer.cast.control.take_over().await
                        {
                            if send_refusal_chan(&out_tx, &error).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        if let Some(x11) = &x11_input {
                            if let Some(event) = parse_cdp_input_for_x11(method, &params_json) {
                                let x11 = Arc::clone(x11);
                                let _ = tokio::task::spawn_blocking(move || {
                                    let _ = x11.lock().apply_input(event);
                                })
                                .await;
                            }
                        } else if let Some(view) = runtime.browsers().view(&session_id) {
                            let tab = view.active_tab.borrow().clone();
                            let _ = call(&view, tab.as_deref(), method, &params_json).await;
                        }
                        runtime.telemetry().publish(Event::new(
                            Category::Cdp,
                            "screencast.input_dispatched",
                            json!({
                                "session_id": session_id,
                                "method": method,
                                "params_len": params_json.len(),
                            }),
                        ));
                    }
                    Err(err) if err.code == ErrorCode::ReadOnlyViolation => {
                        if send_refusal_chan(&out_tx, &err).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => {}
                }
            }
        }
    }

    drop(out_tx);
    writer_task.abort();
    let viewer_id = handle.id();
    drop(viewer);

    runtime.telemetry().publish(Event::new(
        Category::Cdp,
        "screencast.viewer_disconnected",
        json!({
            "session_id": session_id,
            "viewer_id": viewer_id,
        }),
    ));
}

async fn send_refusal_chan(
    out_tx: &tokio::sync::mpsc::Sender<Message>,
    error: &VantaError,
) -> Result<(), ()> {
    let refusal = json!({
        "type": "error",
        "code": "read_only_violation",
        "message": error.message,
    });
    out_tx
        .send(Message::Text(refusal.to_string().into()))
        .await
        .map_err(drop)
}

fn process_rss_mb() -> u64 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(statm) = std::fs::read_to_string("/proc/self/statm")
            && let Some(pages) = statm
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<u64>().ok())
        {
            return (pages * 4096) / (1024 * 1024);
        }
    }
    0
}

fn read_process_cpu_jiffies() -> u64 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(stat) = std::fs::read_to_string("/proc/self/stat")
            && let Some(after_comm) = stat.rsplit_once(')').map(|(_, rest)| rest)
        {
            let mut fields = after_comm.split_whitespace();

            let utime = fields
                .nth(11)
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let stime = fields
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            return utime.saturating_add(stime);
        }
    }
    0
}

fn list_profile_names(profile_root: &std::path::Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(profile_root) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.starts_with('.'))
        .take(24)
        .collect();
    names.sort();
    names
}
