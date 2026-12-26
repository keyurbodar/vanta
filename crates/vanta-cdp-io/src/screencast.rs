use crate::client::CdpTransport;
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Notify, watch};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use vanta_cdp_wire::ControlLock;
use vanta_proto::{ErrorCode, VantaError};

pub type ViewerId = u64;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrameMetadata {
    pub device_width: u32,
    pub device_height: u32,
    #[serde(default)]
    pub offset_top: f64,
    #[serde(default = "default_page_scale")]
    pub page_scale_factor: f64,
    #[serde(default)]
    pub scroll_offset_x: f64,
    #[serde(default)]
    pub scroll_offset_y: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<f64>,
}

fn default_page_scale() -> f64 {
    1.0
}

impl FrameMetadata {
    pub fn new(device_width: u32, device_height: u32) -> Self {
        Self {
            device_width,
            device_height,
            offset_top: 0.0,
            page_scale_factor: 1.0,
            scroll_offset_x: 0.0,
            scroll_offset_y: 0.0,
            timestamp: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ScreencastFrame {
    pub seq: u64,
    pub data: String,
    pub metadata: FrameMetadata,
}

impl ScreencastFrame {
    pub fn to_wire_json(&self) -> Result<String, VantaError> {
        #[derive(Serialize)]
        struct WireFrame<'a> {
            #[serde(rename = "type")]
            msg_type: &'static str,
            seq: u64,
            data: &'a str,
            metadata: &'a FrameMetadata,
        }

        serde_json::to_string(&WireFrame {
            msg_type: "frame",
            seq: self.seq,
            data: &self.data,
            metadata: &self.metadata,
        })
        .map_err(|err| {
            VantaError::with_detail(
                ErrorCode::Internal,
                "failed to serialize screencast frame",
                err.to_string(),
            )
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScreencastParams {
    pub format: String,
    pub quality: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_height: Option<u32>,
    pub every_nth_frame: u32,
}

impl Default for ScreencastParams {
    fn default() -> Self {
        Self {
            format: "jpeg".to_string(),
            quality: 75,
            max_width: Some(1280),
            max_height: Some(720),
            every_nth_frame: 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ViewerMessage {
    Ack {
        seq: u64,
    },
    InputMouse {
        #[serde(rename = "eventType")]
        event_type: String,
        x: f64,
        y: f64,
        #[serde(default)]
        button: Option<String>,
        #[serde(default, rename = "clickCount")]
        click_count: u32,
        #[serde(default, rename = "deltaX")]
        delta_x: f64,
        #[serde(default, rename = "deltaY")]
        delta_y: f64,
        #[serde(default)]
        modifiers: u32,
    },
    InputKeyboard {
        #[serde(rename = "eventType")]
        event_type: String,
        key: String,
        #[serde(default)]
        code: Option<String>,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        modifiers: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewerAction {
    Acked {
        seq: u64,
    },

    DispatchCdp {
        method: &'static str,
        params_json: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScreencastStats {
    pub viewer_count: usize,
    pub frames_published: u64,
    pub frames_delivered: u64,
    pub frames_dropped_backpressure: u64,
    pub frames_ignored_unwatched: u64,
    pub rejected_readonly_inputs: u64,
}

struct ViewerSlot {
    read_only: bool,
    in_flight_seq: Option<u64>,
    pending_latest: Option<Arc<ScreencastFrame>>,
    notify: Arc<Notify>,
}

struct HubInner {
    control: Arc<ControlLock>,
    next_viewer_id: AtomicU64,
    next_seq: AtomicU64,
    frames_published: AtomicU64,
    frames_delivered: AtomicU64,
    frames_dropped_backpressure: AtomicU64,
    frames_ignored_unwatched: AtomicU64,
    rejected_readonly_inputs: AtomicU64,
    viewers: Mutex<HashMap<ViewerId, ViewerSlot>>,
    capture_tx: watch::Sender<bool>,
}

#[derive(Clone)]
pub struct ScreencastHub {
    inner: Arc<HubInner>,
}

impl std::fmt::Debug for ScreencastHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScreencastHub")
            .field("stats", &self.stats())
            .field("control_mode", &self.inner.control.mode())
            .finish()
    }
}

pub struct ViewerHandle {
    id: ViewerId,
    read_only: bool,
    notify: Arc<Notify>,
    hub: ScreencastHub,
}

impl ViewerHandle {
    pub fn id(&self) -> ViewerId {
        self.id
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub fn try_pop_frame(&self) -> Option<Arc<ScreencastFrame>> {
        self.hub.try_pop_next_frame(self.id)
    }

    pub async fn next_frame(&self) -> Arc<ScreencastFrame> {
        loop {
            let notified = self.notify.notified();
            if let Some(frame) = self.hub.try_pop_next_frame(self.id) {
                return frame;
            }
            notified.await;
        }
    }

    pub fn ack(&self, seq: u64) -> bool {
        self.hub.ack(self.id, seq)
    }

    pub fn handle_message(&self, raw_json: &str) -> Result<ViewerAction, VantaError> {
        self.hub.handle_viewer_message(self.id, raw_json)
    }
}

impl Drop for ViewerHandle {
    fn drop(&mut self) {
        self.hub.unregister_viewer(self.id);
    }
}

impl ScreencastHub {
    pub fn new(control: Arc<ControlLock>) -> Self {
        let (capture_tx, _) = watch::channel(false);
        Self {
            inner: Arc::new(HubInner {
                control,
                next_viewer_id: AtomicU64::new(1),
                next_seq: AtomicU64::new(1),
                frames_published: AtomicU64::new(0),
                frames_delivered: AtomicU64::new(0),
                frames_dropped_backpressure: AtomicU64::new(0),
                frames_ignored_unwatched: AtomicU64::new(0),
                rejected_readonly_inputs: AtomicU64::new(0),
                viewers: Mutex::new(HashMap::new()),
                capture_tx,
            }),
        }
    }

    pub fn control(&self) -> &Arc<ControlLock> {
        &self.inner.control
    }

    pub fn viewer_count(&self) -> usize {
        self.inner.viewers.lock().len()
    }

    pub fn should_capture(&self) -> bool {
        self.viewer_count() > 0
    }

    pub fn subscribe_capture_state(&self) -> watch::Receiver<bool> {
        self.inner.capture_tx.subscribe()
    }

    pub fn register_viewer(&self, read_only: bool) -> ViewerHandle {
        let id = self.inner.next_viewer_id.fetch_add(1, Ordering::Relaxed);
        let notify = Arc::new(Notify::new());
        let mut viewers = self.inner.viewers.lock();
        let was_empty = viewers.is_empty();
        viewers.insert(
            id,
            ViewerSlot {
                read_only,
                in_flight_seq: None,
                pending_latest: None,
                notify: Arc::clone(&notify),
            },
        );
        if was_empty {
            let _ = self.inner.capture_tx.send(true);
        }
        ViewerHandle {
            id,
            read_only,
            notify,
            hub: self.clone(),
        }
    }

    fn unregister_viewer(&self, viewer_id: ViewerId) {
        let mut viewers = self.inner.viewers.lock();
        viewers.remove(&viewer_id);
        if viewers.is_empty() {
            let _ = self.inner.capture_tx.send(false);
        }
    }

    pub fn publish_frame(&self, data: String, metadata: FrameMetadata) -> u64 {
        let mut viewers = self.inner.viewers.lock();
        if viewers.is_empty() {
            self.inner
                .frames_ignored_unwatched
                .fetch_add(1, Ordering::Relaxed);
            return 0;
        }

        let seq = self.inner.next_seq.fetch_add(1, Ordering::Relaxed);
        self.inner.frames_published.fetch_add(1, Ordering::Relaxed);
        let frame = Arc::new(ScreencastFrame {
            seq,
            data,
            metadata,
        });

        for slot in viewers.values_mut() {
            if slot.pending_latest.replace(Arc::clone(&frame)).is_some() {
                self.inner
                    .frames_dropped_backpressure
                    .fetch_add(1, Ordering::Relaxed);
            }
            if slot.in_flight_seq.is_none() {
                slot.notify.notify_one();
            }
        }
        seq
    }

    pub fn try_pop_next_frame(&self, viewer_id: ViewerId) -> Option<Arc<ScreencastFrame>> {
        let mut viewers = self.inner.viewers.lock();
        let slot = viewers.get_mut(&viewer_id)?;
        if slot.in_flight_seq.is_some() {
            return None;
        }
        let frame = slot.pending_latest.take()?;
        slot.in_flight_seq = Some(frame.seq);
        self.inner.frames_delivered.fetch_add(1, Ordering::Relaxed);
        Some(frame)
    }

    pub fn ack(&self, viewer_id: ViewerId, seq: u64) -> bool {
        let mut viewers = self.inner.viewers.lock();
        let Some(slot) = viewers.get_mut(&viewer_id) else {
            return false;
        };
        if slot.in_flight_seq.is_some_and(|in_flight| seq >= in_flight) {
            slot.in_flight_seq = None;
            if slot.pending_latest.is_some() {
                slot.notify.notify_one();
            }
            true
        } else {
            false
        }
    }

    pub fn handle_viewer_message(
        &self,
        viewer_id: ViewerId,
        raw_json: &str,
    ) -> Result<ViewerAction, VantaError> {
        let msg: ViewerMessage = serde_json::from_str(raw_json).map_err(|err| {
            VantaError::with_detail(
                ErrorCode::InvalidArgument,
                "invalid screencast viewer message",
                err.to_string(),
            )
        })?;

        match msg {
            ViewerMessage::Ack { seq } => {
                self.ack(viewer_id, seq);
                Ok(ViewerAction::Acked { seq })
            }
            ViewerMessage::InputMouse {
                event_type,
                x,
                y,
                button,
                click_count,
                delta_x,
                delta_y,
                modifiers,
            } => {
                self.enforce_writable(viewer_id)?;
                #[derive(Serialize)]
                #[serde(rename_all = "camelCase")]
                struct CdpMouse<'a> {
                    #[serde(rename = "type")]
                    event_type: &'a str,
                    x: f64,
                    y: f64,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    button: Option<&'a str>,
                    #[serde(skip_serializing_if = "is_zero_u32")]
                    click_count: u32,
                    #[serde(skip_serializing_if = "is_zero_f64")]
                    delta_x: f64,
                    #[serde(skip_serializing_if = "is_zero_f64")]
                    delta_y: f64,
                    #[serde(skip_serializing_if = "is_zero_u32")]
                    modifiers: u32,
                }
                let params_json = serde_json::to_string(&CdpMouse {
                    event_type: &event_type,
                    x,
                    y,
                    button: button.as_deref(),
                    click_count,
                    delta_x,
                    delta_y,
                    modifiers,
                })
                .map_err(|err| {
                    VantaError::with_detail(
                        ErrorCode::Internal,
                        "failed to serialize mouse input CDP params",
                        err.to_string(),
                    )
                })?;
                Ok(ViewerAction::DispatchCdp {
                    method: "Input.dispatchMouseEvent",
                    params_json,
                })
            }
            ViewerMessage::InputKeyboard {
                event_type,
                key,
                code,
                text,
                modifiers,
            } => {
                self.enforce_writable(viewer_id)?;
                #[derive(Serialize)]
                struct CdpKey<'a> {
                    #[serde(rename = "type")]
                    event_type: &'a str,
                    key: &'a str,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    code: Option<&'a str>,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    text: Option<&'a str>,
                    #[serde(skip_serializing_if = "is_zero_u32")]
                    modifiers: u32,
                }
                let non_empty_text = text.as_deref().filter(|s| !s.is_empty());
                let params_json = serde_json::to_string(&CdpKey {
                    event_type: &event_type,
                    key: &key,
                    code: code.as_deref(),
                    text: non_empty_text,
                    modifiers,
                })
                .map_err(|err| {
                    VantaError::with_detail(
                        ErrorCode::Internal,
                        "failed to serialize keyboard input CDP params",
                        err.to_string(),
                    )
                })?;
                Ok(ViewerAction::DispatchCdp {
                    method: "Input.dispatchKeyEvent",
                    params_json,
                })
            }
        }
    }

    pub async fn sync_cdp_capture(
        &self,
        transport: &dyn CdpTransport,
        session_id: Option<&str>,
        params: &ScreencastParams,
        currently_capturing: &mut bool,
        timeout_ms: u64,
    ) -> Result<(), VantaError> {
        let want_capture = self.should_capture();
        if want_capture && !*currently_capturing {
            let params_json = serde_json::to_string(params).map_err(|err| {
                VantaError::with_detail(
                    ErrorCode::Internal,
                    "failed to serialize Page.startScreencast params",
                    err.to_string(),
                )
            })?;
            transport
                .call(
                    "Page.startScreencast",
                    Some(&params_json),
                    session_id,
                    timeout_ms,
                )
                .await?;
            *currently_capturing = true;
        } else if !want_capture && *currently_capturing {
            transport
                .call("Page.stopScreencast", None, session_id, timeout_ms)
                .await?;
            *currently_capturing = false;
        }
        Ok(())
    }

    pub async fn serve_viewer_ws<S>(
        &self,
        ws_stream: WebSocketStream<S>,
        read_only: bool,
        cdp: Option<(Arc<dyn CdpTransport>, Option<String>, u64)>,
    ) -> Result<(), VantaError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let handle = self.register_viewer(read_only);
        let (mut ws_sink, mut ws_read) = ws_stream.split();

        loop {
            tokio::select! {
                frame = handle.next_frame() => {
                    let wire = frame.to_wire_json()?;
                    if ws_sink.send(Message::Text(wire.into())).await.is_err() {
                        break;
                    }
                }
                incoming = ws_read.next() => {
                    let raw_text = match incoming {
                        Some(Ok(Message::Text(text))) => text.to_string(),
                        Some(Ok(Message::Binary(bin))) => {
                            match String::from_utf8(bin.to_vec()) {
                                Ok(s) => s,
                                Err(_) => continue,
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            if ws_sink.send(Message::Pong(payload)).await.is_err() {
                                break;
                            }
                            continue;
                        }
                        Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => continue,
                        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    };

                    match handle.handle_message(&raw_text) {
                        Ok(ViewerAction::Acked { .. }) => {}
                        Ok(ViewerAction::DispatchCdp { method, params_json }) => {
                            if let Some((ref transport, ref session_id, timeout_ms)) = cdp {
                                let _ = transport
                                    .call(method, Some(&params_json), session_id.as_deref(), timeout_ms)
                                    .await;
                            }
                        }
                        Err(err) if err.code == ErrorCode::ReadOnlyViolation => {
                            let err_json = serde_json::json!({
                                "type": "error",
                                "code": "read_only_violation",
                                "message": err.message,
                            })
                            .to_string();
                            if ws_sink.send(Message::Text(err_json.into())).await.is_err() {
                                break;
                            }
                        }
                        Err(_) => {}
                    }
                }
            }
        }

        drop(handle);
        Ok(())
    }

    pub fn stats(&self) -> ScreencastStats {
        ScreencastStats {
            viewer_count: self.viewer_count(),
            frames_published: self.inner.frames_published.load(Ordering::Relaxed),
            frames_delivered: self.inner.frames_delivered.load(Ordering::Relaxed),
            frames_dropped_backpressure: self
                .inner
                .frames_dropped_backpressure
                .load(Ordering::Relaxed),
            frames_ignored_unwatched: self.inner.frames_ignored_unwatched.load(Ordering::Relaxed),
            rejected_readonly_inputs: self.inner.rejected_readonly_inputs.load(Ordering::Relaxed),
        }
    }

    fn enforce_writable(&self, viewer_id: ViewerId) -> Result<(), VantaError> {
        let viewer_read_only = {
            let viewers = self.inner.viewers.lock();
            let slot = viewers
                .get(&viewer_id)
                .ok_or_else(|| VantaError::new(ErrorCode::NotFound, "unknown screencast viewer"))?;
            slot.read_only
        };

        if viewer_read_only {
            self.inner
                .rejected_readonly_inputs
                .fetch_add(1, Ordering::Relaxed);
            return Err(VantaError::new(
                ErrorCode::ReadOnlyViolation,
                "viewer connection is read-only",
            ));
        }

        if let Err(err) = self.inner.control.take_over() {
            if err.code == ErrorCode::ReadOnlyViolation {
                self.inner
                    .rejected_readonly_inputs
                    .fetch_add(1, Ordering::Relaxed);
            }
            return Err(err);
        }

        Ok(())
    }
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

fn is_zero_f64(v: &f64) -> bool {
    *v == 0.0
}
