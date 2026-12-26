use bytes::BytesMut;
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde_json::value::RawValue;
use std::borrow::Cow;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{WebSocketStream, connect_async};
use vanta_cdp_wire::{CallId, CdpError, CdpMessage, CdpRequest};
use vanta_proto::{ErrorCode, VantaError};

pub const DEFAULT_EVENT_CHANNEL_CAPACITY: usize = 256;

pub const DEFAULT_WRITE_QUEUE_CAPACITY: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdpEventFrame {
    pub method: String,
    pub params: Option<String>,
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CdpClientConfig {
    pub event_channel_capacity: usize,
    pub write_queue_capacity: usize,
}

impl Default for CdpClientConfig {
    fn default() -> Self {
        Self {
            event_channel_capacity: DEFAULT_EVENT_CHANNEL_CAPACITY,
            write_queue_capacity: DEFAULT_WRITE_QUEUE_CAPACITY,
        }
    }
}

pub trait CdpTransport: Send + Sync {
    fn call<'a>(
        &'a self,
        method: &'a str,
        params_json: Option<&'a str>,
        session_id: Option<&'a str>,
        timeout_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<String, VantaError>> + Send + 'a>>;

    fn subscribe_events(&self) -> broadcast::Receiver<CdpEventFrame>;

    fn close<'a>(&'a self) -> Pin<Box<dyn Future<Output = Result<(), VantaError>> + Send + 'a>>;
}

impl<T: CdpTransport + ?Sized> CdpTransport for Arc<T> {
    fn call<'a>(
        &'a self,
        method: &'a str,
        params_json: Option<&'a str>,
        session_id: Option<&'a str>,
        timeout_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<String, VantaError>> + Send + 'a>> {
        (**self).call(method, params_json, session_id, timeout_ms)
    }

    fn subscribe_events(&self) -> broadcast::Receiver<CdpEventFrame> {
        (**self).subscribe_events()
    }

    fn close<'a>(&'a self) -> Pin<Box<dyn Future<Output = Result<(), VantaError>> + Send + 'a>> {
        (**self).close()
    }
}

enum OutboundCmd {
    Text(String),
    Close(oneshot::Sender<()>),
}

type PendingMap = Mutex<HashMap<CallId, oneshot::Sender<Result<String, VantaError>>>>;

struct ClientInner {
    next_id: AtomicI64,
    closed: AtomicBool,
    pending: PendingMap,
    outbound_tx: mpsc::Sender<OutboundCmd>,
    events_tx: broadcast::Sender<CdpEventFrame>,
    io_task: Mutex<Option<JoinHandle<()>>>,
}

#[derive(Clone)]
pub struct CdpClient {
    inner: Arc<ClientInner>,
}

impl std::fmt::Debug for CdpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CdpClient")
            .field("closed", &self.inner.closed.load(Ordering::Acquire))
            .field("pending_calls", &self.inner.pending.lock().len())
            .finish()
    }
}

impl CdpClient {
    pub async fn connect(url: &str) -> Result<Self, VantaError> {
        Self::connect_with_config(url, CdpClientConfig::default()).await
    }

    pub async fn connect_with_config(
        url: &str,
        config: CdpClientConfig,
    ) -> Result<Self, VantaError> {
        let (ws_stream, _response) = connect_async(url).await.map_err(|err| {
            VantaError::with_detail(
                ErrorCode::TransportFailed,
                format!("failed to connect to CDP WebSocket '{url}'"),
                err.to_string(),
            )
        })?;
        Ok(Self::from_ws_stream(ws_stream, config))
    }

    pub fn from_ws_stream<S>(ws_stream: WebSocketStream<S>, config: CdpClientConfig) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let event_cap = config.event_channel_capacity.max(1);
        let write_cap = config.write_queue_capacity.max(1);
        let (outbound_tx, outbound_rx) = mpsc::channel(write_cap);
        let (events_tx, _) = broadcast::channel(event_cap);

        let inner = Arc::new(ClientInner {
            next_id: AtomicI64::new(1),
            closed: AtomicBool::new(false),
            pending: Mutex::new(HashMap::new()),
            outbound_tx,
            events_tx,
            io_task: Mutex::new(None),
        });

        let task_inner = Arc::clone(&inner);
        let handle = tokio::spawn(async move {
            run_io_loop(ws_stream, outbound_rx, task_inner).await;
        });
        *inner.io_task.lock() = Some(handle);

        Self { inner }
    }

    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::Acquire)
    }

    pub async fn call(
        &self,
        method: &str,
        params_json: Option<&str>,
        session_id: Option<&str>,
        timeout_ms: u64,
    ) -> Result<String, VantaError> {
        if self.is_closed() {
            return Err(VantaError::new(
                ErrorCode::TransportFailed,
                "CDP client is closed",
            ));
        }

        let raw_params: Option<Box<RawValue>> = match params_json {
            Some(raw) => Some(serde_json::from_str::<Box<RawValue>>(raw).map_err(|err| {
                VantaError::with_detail(
                    ErrorCode::InvalidArgument,
                    format!("invalid JSON params for CDP method '{method}'"),
                    err.to_string(),
                )
            })?),
            None => None,
        };

        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let mut buf = BytesMut::with_capacity(128 + params_json.map_or(0, str::len));
        let req = CdpRequest {
            id,
            method: Cow::Borrowed(method),
            params: raw_params.as_deref(),
            session_id: session_id.map(Cow::Borrowed),
        };
        req.encode_request_into(&mut buf);

        let frame_text = String::from_utf8(buf.to_vec()).map_err(|err| {
            VantaError::with_detail(
                ErrorCode::Internal,
                "encoded CDP request was not valid UTF-8",
                err.to_string(),
            )
        })?;

        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.inner.pending.lock();
            if self.inner.closed.load(Ordering::Acquire) {
                return Err(VantaError::new(
                    ErrorCode::TransportFailed,
                    "CDP client is closed",
                ));
            }
            pending.insert(id, tx);
        }

        if self
            .inner
            .outbound_tx
            .send(OutboundCmd::Text(frame_text))
            .await
            .is_err()
        {
            self.inner.pending.lock().remove(&id);
            return Err(VantaError::new(
                ErrorCode::TransportFailed,
                "CDP client transport closed while sending request",
            ));
        }

        let duration = Duration::from_millis(timeout_ms);
        match tokio::time::timeout(duration, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(VantaError::new(
                ErrorCode::TransportFailed,
                format!("CDP connection closed while awaiting reply for '{method}'"),
            )),
            Err(_) => {
                self.inner.pending.lock().remove(&id);
                Err(VantaError::new(
                    ErrorCode::Timeout,
                    format!("CDP call '{method}' timed out after {timeout_ms}ms"),
                ))
            }
        }
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<CdpEventFrame> {
        self.inner.events_tx.subscribe()
    }

    pub async fn close(&self) -> Result<(), VantaError> {
        if self.inner.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }

        let (ack_tx, ack_rx) = oneshot::channel();
        if self
            .inner
            .outbound_tx
            .send(OutboundCmd::Close(ack_tx))
            .await
            .is_ok()
        {
            let _ = tokio::time::timeout(Duration::from_secs(2), ack_rx).await;
        }

        fail_all_pending(&self.inner.pending, "CDP client closed");

        let handle = self.inner.io_task.lock().take();
        if let Some(handle) = handle {
            let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        }
        Ok(())
    }
}

impl CdpTransport for CdpClient {
    fn call<'a>(
        &'a self,
        method: &'a str,
        params_json: Option<&'a str>,
        session_id: Option<&'a str>,
        timeout_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<String, VantaError>> + Send + 'a>> {
        Box::pin(async move { self.call(method, params_json, session_id, timeout_ms).await })
    }

    fn subscribe_events(&self) -> broadcast::Receiver<CdpEventFrame> {
        self.subscribe_events()
    }

    fn close<'a>(&'a self) -> Pin<Box<dyn Future<Output = Result<(), VantaError>> + Send + 'a>> {
        Box::pin(async move { self.close().await })
    }
}

async fn run_io_loop<S>(
    ws_stream: WebSocketStream<S>,
    mut outbound_rx: mpsc::Receiver<OutboundCmd>,
    inner: Arc<ClientInner>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut ws_sink, mut ws_read) = ws_stream.split();
    let mut disconnect_reason = "CDP WebSocket closed".to_string();

    loop {
        tokio::select! {
            cmd = outbound_rx.recv() => {
                match cmd {
                    Some(OutboundCmd::Text(text)) => {
                        if let Err(err) = ws_sink.send(Message::Text(text.into())).await {
                            disconnect_reason = format!("CDP WebSocket send error: {err}");
                            break;
                        }
                    }
                    Some(OutboundCmd::Close(ack)) => {
                        let _ = ws_sink.send(Message::Close(None)).await;
                        let _ = ws_sink.close().await;
                        let _ = ack.send(());
                        disconnect_reason = "CDP client closed".to_string();
                        break;
                    }
                    None => {
                        let _ = ws_sink.send(Message::Close(None)).await;
                        let _ = ws_sink.close().await;
                        break;
                    }
                }
            }
            incoming = ws_read.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        handle_incoming_bytes(text.as_bytes(), &inner);
                    }
                    Some(Ok(Message::Binary(bytes))) => {
                        handle_incoming_bytes(&bytes, &inner);
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if let Err(err) = ws_sink.send(Message::Pong(payload)).await {
                            disconnect_reason = format!("CDP WebSocket pong error: {err}");
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => {}
                    Some(Ok(Message::Close(_))) => {
                        disconnect_reason = "CDP peer closed WebSocket".to_string();
                        break;
                    }
                    Some(Err(err)) => {
                        disconnect_reason = format!("CDP WebSocket receive error: {err}");
                        break;
                    }
                    None => {
                        disconnect_reason = "CDP WebSocket stream ended".to_string();
                        break;
                    }
                }
            }
        }
    }

    inner.closed.store(true, Ordering::Release);
    fail_all_pending(&inner.pending, &disconnect_reason);
}

fn handle_incoming_bytes(frame: &[u8], inner: &ClientInner) {
    let Ok(msg) = CdpMessage::decode(frame) else {
        return;
    };
    match msg {
        CdpMessage::Response(response) => {
            let sender = inner.pending.lock().remove(&response.id);
            if let Some(sender) = sender {
                let outcome = match response.outcome {
                    Ok(raw) => Ok(raw.get().to_owned()),
                    Err(cdp_err) => Err(map_cdp_error(&cdp_err)),
                };
                let _ = sender.send(outcome);
            }
        }
        CdpMessage::Event(event) => {
            let frame = CdpEventFrame {
                method: event.method.into_owned(),
                params: event.params.map(|p| p.get().to_owned()),
                session_id: event.session_id.map(Cow::into_owned),
            };
            let _ = inner.events_tx.send(frame);
        }
        CdpMessage::Request(_) => {}
    }
}

fn fail_all_pending(pending: &PendingMap, reason: &str) {
    let mut guard = pending.lock();
    for (_id, tx) in guard.drain() {
        let _ = tx.send(Err(VantaError::new(ErrorCode::TransportFailed, reason)));
    }
}

pub fn map_cdp_error(err: &CdpError<'_>) -> VantaError {
    let data_str = err.data.map(|d| d.get());
    let code = match data_str {
        Some("\"read_only_violation\"") => ErrorCode::ReadOnlyViolation,
        Some("\"human_takeover_active\"") => ErrorCode::HumanTakeoverActive,
        Some("\"target_crashed\"") => ErrorCode::TargetCrashed,
        Some("\"policy_denied\"") => ErrorCode::PolicyDenied,
        Some("\"not_found\"") => ErrorCode::NotFound,
        Some("\"invalid_argument\"") => ErrorCode::InvalidArgument,
        Some("\"transport_failed\"") => ErrorCode::TransportFailed,
        _ => match err.code {
            -32602 => ErrorCode::InvalidArgument,
            -32001 => ErrorCode::NotFound,
            _ => ErrorCode::Internal,
        },
    };
    let detail = match data_str {
        Some(data) => format!("cdp_code={}, data={data}", err.code),
        None => format!("cdp_code={}", err.code),
    };
    VantaError::with_detail(code, err.message.as_ref(), detail)
}
