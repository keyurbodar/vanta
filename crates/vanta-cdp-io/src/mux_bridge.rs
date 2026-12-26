use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{WebSocketStream, connect_async};
use vanta_cdp_wire::{
    CdpMux, ClientId, ClientOutcome, ControlLock, Destination, EngineOutcome, MuxOutput,
    ReplyOrdering,
};
use vanta_proto::{ErrorCode, VantaError};

const BRIDGE_CMD_CAPACITY: usize = 256;
const CLIENT_OUTBOUND_CAPACITY: usize = 256;
const DEFAULT_ATTACH_TIMEOUT_MS: u64 = 10_000;

enum BridgeCmd {
    AddClient {
        ordering: ReplyOrdering,
        ready_tx: oneshot::Sender<Result<(ClientId, mpsc::Receiver<Bytes>), VantaError>>,
    },
    ClientFrame {
        client_id: ClientId,
        frame: Bytes,
        outcome_tx: oneshot::Sender<Result<ClientOutcome, VantaError>>,
    },
    RemoveClient {
        client_id: ClientId,
    },
    Shutdown {
        ack: oneshot::Sender<()>,
    },
}

#[derive(Clone)]
pub struct CdpMuxBridge {
    control: Arc<ControlLock>,
    cmd_tx: mpsc::Sender<BridgeCmd>,
    closed: Arc<AtomicBool>,
}

impl std::fmt::Debug for CdpMuxBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CdpMuxBridge")
            .field("control_mode", &self.control.mode())
            .field("closed", &self.closed.load(Ordering::Acquire))
            .finish()
    }
}

pub struct MuxClientHandle {
    client_id: ClientId,
    cmd_tx: mpsc::Sender<BridgeCmd>,
    rx: mpsc::Receiver<Bytes>,
    detached: bool,
}

impl MuxClientHandle {
    pub fn client_id(&self) -> ClientId {
        self.client_id
    }

    pub async fn send_frame(&self, frame: impl Into<Bytes>) -> Result<ClientOutcome, VantaError> {
        let (outcome_tx, outcome_rx) = oneshot::channel();
        self.cmd_tx
            .send(BridgeCmd::ClientFrame {
                client_id: self.client_id,
                frame: frame.into(),
                outcome_tx,
            })
            .await
            .map_err(|_| VantaError::new(ErrorCode::TransportFailed, "CDP mux bridge is closed"))?;
        outcome_rx.await.map_err(|_| {
            VantaError::new(
                ErrorCode::TransportFailed,
                "CDP mux bridge terminated before routing frame",
            )
        })?
    }

    pub async fn recv_frame(&mut self) -> Option<Bytes> {
        self.rx.recv().await
    }

    pub async fn detach(mut self) {
        self.detached = true;
        let _ = self
            .cmd_tx
            .send(BridgeCmd::RemoveClient {
                client_id: self.client_id,
            })
            .await;
    }
}

impl Drop for MuxClientHandle {
    fn drop(&mut self) {
        if !self.detached {
            let _ = self.cmd_tx.try_send(BridgeCmd::RemoveClient {
                client_id: self.client_id,
            });
        }
    }
}

impl CdpMuxBridge {
    pub async fn connect(
        engine_ws_url: &str,
        control: Arc<ControlLock>,
    ) -> Result<Self, VantaError> {
        let (ws_stream, _resp) = connect_async(engine_ws_url).await.map_err(|err| {
            VantaError::with_detail(
                ErrorCode::TransportFailed,
                format!("failed to connect CdpMuxBridge to '{engine_ws_url}'"),
                err.to_string(),
            )
        })?;
        Ok(Self::from_ws_stream(ws_stream, control))
    }

    pub fn from_ws_stream<S>(ws_stream: WebSocketStream<S>, control: Arc<ControlLock>) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (cmd_tx, cmd_rx) = mpsc::channel(BRIDGE_CMD_CAPACITY);
        let closed = Arc::new(AtomicBool::new(false));
        let task_closed = Arc::clone(&closed);
        let task_control = Arc::clone(&control);

        tokio::spawn(async move {
            run_mux_loop(ws_stream, task_control, cmd_rx, task_closed).await;
        });

        Self {
            control,
            cmd_tx,
            closed,
        }
    }

    pub fn control(&self) -> &Arc<ControlLock> {
        &self.control
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub async fn attach_client(
        &self,
        ordering: ReplyOrdering,
    ) -> Result<MuxClientHandle, VantaError> {
        self.attach_client_with_timeout(ordering, DEFAULT_ATTACH_TIMEOUT_MS)
            .await
    }

    pub async fn attach_client_with_timeout(
        &self,
        ordering: ReplyOrdering,
        timeout_ms: u64,
    ) -> Result<MuxClientHandle, VantaError> {
        if self.is_closed() {
            return Err(VantaError::new(
                ErrorCode::TransportFailed,
                "CDP mux bridge is closed",
            ));
        }
        let (ready_tx, ready_rx) = oneshot::channel();
        self.cmd_tx
            .send(BridgeCmd::AddClient { ordering, ready_tx })
            .await
            .map_err(|_| VantaError::new(ErrorCode::TransportFailed, "CDP mux bridge is closed"))?;

        let (client_id, rx) = tokio::time::timeout(Duration::from_millis(timeout_ms), ready_rx)
            .await
            .map_err(|_| {
                VantaError::new(
                    ErrorCode::Timeout,
                    format!("timed out waiting for CDP mux client root session ({timeout_ms}ms)"),
                )
            })?
            .map_err(|_| {
                VantaError::new(
                    ErrorCode::TransportFailed,
                    "CDP mux bridge closed before client attached",
                )
            })??;

        Ok(MuxClientHandle {
            client_id,
            cmd_tx: self.cmd_tx.clone(),
            rx,
            detached: false,
        })
    }

    pub async fn serve_client_ws<S>(
        &self,
        ws_stream: WebSocketStream<S>,
        ordering: ReplyOrdering,
    ) -> Result<(), VantaError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let mut handle = self.attach_client(ordering).await?;
        let (mut ws_sink, mut ws_read) = ws_stream.split();

        loop {
            tokio::select! {
                outbound = handle.recv_frame() => {
                    let Some(frame) = outbound else {
                        let _ = ws_sink.send(Message::Close(None)).await;
                        break;
                    };
                    let text = String::from_utf8(frame.to_vec()).map_err(|err| {
                        VantaError::with_detail(
                            ErrorCode::Internal,
                            "mux produced non-UTF-8 CDP frame",
                            err.to_string(),
                        )
                    })?;
                    if ws_sink.send(Message::Text(text.into())).await.is_err() {
                        break;
                    }
                }
                incoming = ws_read.next() => {
                    match incoming {
                        Some(Ok(Message::Text(text))) => {
                            let bytes = Bytes::copy_from_slice(text.as_bytes());
                            if handle.send_frame(bytes).await.is_err() {
                                break;
                            }
                        }
                        Some(Ok(Message::Binary(bin))) => {
                            if handle.send_frame(bin).await.is_err() {
                                break;
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            if ws_sink.send(Message::Pong(payload)).await.is_err() {
                                break;
                            }
                        }
                        Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => {}
                        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    }
                }
            }
        }

        handle.detach().await;
        Ok(())
    }

    pub async fn close(&self) -> Result<(), VantaError> {
        if self.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let (ack_tx, ack_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(BridgeCmd::Shutdown { ack: ack_tx })
            .await
            .is_ok()
        {
            let _ = tokio::time::timeout(Duration::from_secs(2), ack_rx).await;
        }
        Ok(())
    }
}

struct PendingReady {
    ready_tx: oneshot::Sender<Result<(ClientId, mpsc::Receiver<Bytes>), VantaError>>,
    rx: mpsc::Receiver<Bytes>,
}

async fn run_mux_loop<S>(
    ws_stream: WebSocketStream<S>,
    control: Arc<ControlLock>,
    mut cmd_rx: mpsc::Receiver<BridgeCmd>,
    closed: Arc<AtomicBool>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut engine_sink, mut engine_read) = ws_stream.split();
    let mut mux = CdpMux::new(control);
    let mut out = MuxOutput::new();
    let mut clients: HashMap<ClientId, mpsc::Sender<Bytes>> = HashMap::new();
    let mut pending_ready: HashMap<ClientId, PendingReady> = HashMap::new();

    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(BridgeCmd::AddClient { ordering, ready_tx }) => {
                        let client_id = mux.add_client(ordering, &mut out);
                        let (tx, rx) = mpsc::channel(CLIENT_OUTBOUND_CAPACITY);
                        clients.insert(client_id, tx);
                        pending_ready.insert(client_id, PendingReady { ready_tx, rx });
                        if flush_mux_output(&mut mux, &mut out, &mut engine_sink, &mut clients, &mut pending_ready).await.is_err() {
                            break;
                        }
                    }
                    Some(BridgeCmd::ClientFrame { client_id, frame, outcome_tx }) => {
                        let res = mux.handle_client_frame(client_id, &frame, &mut out);
                        if flush_mux_output(&mut mux, &mut out, &mut engine_sink, &mut clients, &mut pending_ready).await.is_err() {
                            let _ = outcome_tx.send(Err(VantaError::new(
                                ErrorCode::TransportFailed,
                                "engine connection lost",
                            )));
                            break;
                        }
                        let _ = outcome_tx.send(res);
                    }
                    Some(BridgeCmd::RemoveClient { client_id }) => {
                        clients.remove(&client_id);
                        pending_ready.remove(&client_id);
                        mux.remove_client(client_id, &mut out);
                        if flush_mux_output(&mut mux, &mut out, &mut engine_sink, &mut clients, &mut pending_ready).await.is_err() {
                            break;
                        }
                    }
                    Some(BridgeCmd::Shutdown { ack }) => {
                        let _ = engine_sink.send(Message::Close(None)).await;
                        let _ = engine_sink.close().await;
                        let _ = ack.send(());
                        break;
                    }
                    None => {
                        let _ = engine_sink.send(Message::Close(None)).await;
                        let _ = engine_sink.close().await;
                        break;
                    }
                }
            }
            incoming = engine_read.next() => {
                let bytes: Vec<u8> = match incoming {
                    Some(Ok(Message::Text(text))) => text.as_bytes().to_vec(),
                    Some(Ok(Message::Binary(bin))) => bin.to_vec(),
                    Some(Ok(Message::Ping(payload))) => {
                        if engine_sink.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                        continue;
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => continue,
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                };

                match mux.handle_engine_frame(&bytes, &mut out) {
                    Ok(EngineOutcome::ClientReady(client_id)) => {
                        if flush_mux_output(&mut mux, &mut out, &mut engine_sink, &mut clients, &mut pending_ready).await.is_err() {
                            break;
                        }
                        if let Some(pending) = pending_ready.remove(&client_id) {
                            let _ = pending.ready_tx.send(Ok((client_id, pending.rx)));
                        }
                    }
                    Ok(EngineOutcome::ClientClosed(client_id, err)) => {
                        let _ = flush_mux_output(&mut mux, &mut out, &mut engine_sink, &mut clients, &mut pending_ready).await;
                        clients.remove(&client_id);
                        if let Some(pending) = pending_ready.remove(&client_id) {
                            let _ = pending.ready_tx.send(Err(err));
                        }
                    }
                    Ok(EngineOutcome::Routed(_)) | Ok(EngineOutcome::Ignored) => {
                        if flush_mux_output(&mut mux, &mut out, &mut engine_sink, &mut clients, &mut pending_ready).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        }
    }

    closed.store(true, Ordering::Release);
    mux.engine_lost(&mut out);
    let _ = flush_mux_output(
        &mut mux,
        &mut out,
        &mut engine_sink,
        &mut clients,
        &mut pending_ready,
    )
    .await;

    for (_id, pending) in pending_ready.drain() {
        let _ = pending.ready_tx.send(Err(VantaError::new(
            ErrorCode::TransportFailed,
            "engine connection closed before client attached",
        )));
    }
    clients.clear();
}

async fn flush_mux_output<SinkT, E>(
    mux: &mut CdpMux,
    out: &mut MuxOutput,
    engine_sink: &mut SinkT,
    clients: &mut HashMap<ClientId, mpsc::Sender<Bytes>>,
    pending_ready: &mut HashMap<ClientId, PendingReady>,
) -> Result<(), ()>
where
    SinkT: futures_util::Sink<Message, Error = E> + Unpin,
{
    while !out.is_empty() {
        let mut disconnected = Vec::new();
        let mut send_failed = false;
        for (dest, frame) in out.frames() {
            match dest {
                Destination::Engine => {
                    let Ok(text) = std::str::from_utf8(frame) else {
                        continue;
                    };
                    if engine_sink
                        .send(Message::Text(text.to_owned().into()))
                        .await
                        .is_err()
                    {
                        send_failed = true;
                        break;
                    }
                }
                Destination::Client(client_id) => {
                    if let Some(tx) = clients.get(&client_id)
                        && tx.try_send(Bytes::copy_from_slice(frame)).is_err()
                    {
                        clients.remove(&client_id);
                        disconnected.push(client_id);
                    }
                }
            }
        }
        out.clear();
        if send_failed {
            return Err(());
        }
        for client_id in disconnected {
            pending_ready.remove(&client_id);
            mux.remove_client(client_id, out);
        }
    }
    Ok(())
}
