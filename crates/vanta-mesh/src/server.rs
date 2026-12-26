use crate::frame::{FrameError, MeshFrame};
use crate::protocol::{
    CloseSessionMeshRequest, CreateSessionMeshRequest, MeshDatagram, MeshLiveViewFrame,
    MeshLiveViewOpen, MeshRequest, MeshResponse,
};
use crate::tls::{ClientAuth, MeshRole, NodeIdentity, PeerTrust, server_tls, tls_error};
use crate::transport::{
    CLOSE_NORMAL, decode_datagram, read_frame, send_datagram, transport_config, transport_failed,
};
use crate::tunnel::{LiveViewIo, connect_local};
use quinn::crypto::rustls::QuicServerConfig;
use quinn::{Connection, Endpoint, Incoming, RecvStream, SendStream};
use rustls::pki_types::CertificateDer;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Semaphore, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::timeout;
use vanta_proto::{ErrorCode, VantaError};

pub trait MeshHandler: Send + Sync + 'static {
    fn handle_request(
        &self,
        peer: &MeshPeer,
        request: MeshRequest,
    ) -> impl Future<Output = Result<MeshResponse, VantaError>> + Send;

    fn create_session(
        &self,
        _peer: &MeshPeer,
        request: CreateSessionMeshRequest,
    ) -> impl Future<Output = Result<MeshResponse, VantaError>> + Send {
        std::future::ready(Ok(MeshResponse::SessionCreated {
            session_id: request.session_id,
            ready: false,
        }))
    }

    fn close_session(
        &self,
        _peer: &MeshPeer,
        _request: CloseSessionMeshRequest,
    ) -> impl Future<Output = Result<MeshResponse, VantaError>> + Send {
        std::future::ready(Err(VantaError::new(
            ErrorCode::UnsupportedByEngine,
            "this node does not manage sessions over the mesh",
        )))
    }

    fn open_live_view(
        &self,
        _peer: &MeshPeer,
        open: MeshLiveViewOpen,
    ) -> impl Future<Output = Result<Box<dyn LiveViewIo>, VantaError>> + Send {
        async move {
            let stream = connect_local(&open).await?;
            Ok(Box::new(stream) as Box<dyn LiveViewIo>)
        }
    }

    fn handle_datagram(&self, _peer: &MeshPeer, _datagram: MeshDatagram) {}
}

#[derive(Debug, Clone)]
pub struct MeshPeer {
    connection: Connection,
    certificate: Option<CertificateDer<'static>>,
    role: Option<MeshRole>,
}

impl MeshPeer {
    fn new(connection: Connection) -> Self {
        let certificate = connection
            .peer_identity()
            .and_then(|id| id.downcast::<Vec<CertificateDer<'static>>>().ok())
            .and_then(|chain| chain.first().cloned());
        Self {
            connection,
            role: certificate.as_ref().and_then(MeshRole::of_certificate),
            certificate,
        }
    }

    pub fn remote_addr(&self) -> SocketAddr {
        self.connection.remote_address()
    }

    pub fn certificate(&self) -> Option<&CertificateDer<'static>> {
        self.certificate.as_ref()
    }

    pub fn role(&self) -> Option<MeshRole> {
        self.role
    }

    pub fn max_datagram_size(&self) -> Option<usize> {
        self.connection.max_datagram_size()
    }

    pub fn send_datagram(&self, datagram: MeshDatagram) -> Result<(), VantaError> {
        send_datagram(&self.connection, datagram)
    }
}

#[derive(Debug)]
pub struct MeshServerConfig {
    pub bind_addr: SocketAddr,
    pub identity: NodeIdentity,
    pub client_auth: ClientAuth,

    pub max_connections: usize,

    pub max_streams: u32,
    pub idle_timeout: Duration,

    pub io_timeout: Duration,

    pub drain_timeout: Duration,
}

impl MeshServerConfig {
    pub fn new(bind_addr: SocketAddr, identity: NodeIdentity, client_auth: ClientAuth) -> Self {
        Self {
            bind_addr,
            identity,
            client_auth,
            max_connections: 1024,
            max_streams: 128,
            idle_timeout: Duration::from_secs(30),
            io_timeout: Duration::from_secs(60),
            drain_timeout: Duration::from_secs(10),
        }
    }
}

#[derive(Debug)]
pub struct MeshServer {
    local_addr: SocketAddr,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

struct Shared<H> {
    handler: H,

    role_required: bool,
    io_timeout: Duration,
    drain_timeout: Duration,
    max_tunnels: usize,
}

impl MeshServer {
    pub fn bind<H: MeshHandler>(config: MeshServerConfig, handler: H) -> Result<Self, VantaError> {
        let tls = server_tls(&config.identity, &config.client_auth)?;
        let crypto = QuicServerConfig::try_from(tls)
            .map_err(|e| tls_error("TLS config unusable for QUIC", e))?;
        let mut quic = quinn::ServerConfig::with_crypto(Arc::new(crypto));
        quic.transport_config(Arc::new(transport_config(
            config.idle_timeout,
            config.max_streams,
            None,
        )?));
        let endpoint = Endpoint::server(quic, config.bind_addr)
            .map_err(|e| transport_failed("cannot bind mesh server", e))?;
        let local_addr = endpoint
            .local_addr()
            .map_err(|e| transport_failed("cannot read mesh server address", e))?;
        let shared = Arc::new(Shared {
            handler,
            role_required: matches!(config.client_auth, ClientAuth::Required(PeerTrust::Ca(_))),
            io_timeout: config.io_timeout,
            drain_timeout: config.drain_timeout,

            max_tunnels: usize::try_from(config.max_streams / 2).unwrap_or(usize::MAX),
        });
        let (stop, stopped) = watch::channel(false);
        let task = tokio::spawn(accept_loop(
            endpoint,
            shared,
            config.max_connections,
            stopped,
        ));
        Ok(Self {
            local_addr,
            stop,
            task,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub async fn shutdown(self) -> Result<(), VantaError> {
        self.stop.send_replace(true);
        self.task.await.map_err(|e| {
            VantaError::with_detail(
                ErrorCode::Internal,
                "mesh server task failed",
                e.to_string(),
            )
        })
    }
}

async fn wait_stop(stopped: &mut watch::Receiver<bool>) {
    let _ = stopped.wait_for(|stop| *stop).await;
}

async fn accept_loop<H: MeshHandler>(
    endpoint: Endpoint,
    shared: Arc<Shared<H>>,
    max_connections: usize,
    mut stopped: watch::Receiver<bool>,
) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            () = wait_stop(&mut stopped) => break,
            Some(_) = connections.join_next() => {}
            incoming = endpoint.accept() => match incoming {
                None => break,
                Some(incoming) if connections.len() >= max_connections => incoming.refuse(),
                Some(incoming) => {
                    connections.spawn(serve_connection(incoming, shared.clone(), stopped.clone()));
                }
            },
        }
    }
    endpoint.set_server_config(None);

    while connections.join_next().await.is_some() {}
    endpoint.close(CLOSE_NORMAL, b"shutdown");
    let _ = timeout(shared.drain_timeout, endpoint.wait_idle()).await;
}

async fn serve_connection<H: MeshHandler>(
    incoming: Incoming,
    shared: Arc<Shared<H>>,
    mut stopped: watch::Receiver<bool>,
) {
    let connection = tokio::select! {
        () = wait_stop(&mut stopped) => return,
        result = incoming => match result {
            Ok(connection) => connection,

            Err(_) => return,
        },
    };
    let peer = MeshPeer::new(connection.clone());
    let tunnels = Arc::new(Semaphore::new(shared.max_tunnels));
    let mut requests = JoinSet::new();
    loop {
        tokio::select! {
            () = wait_stop(&mut stopped) => break,
            Some(_) = requests.join_next() => {}
            stream = connection.accept_bi() => match stream {
                Ok((send, recv)) => {
                    requests.spawn(serve_stream(
                        (send, recv),
                        shared.clone(),
                        peer.clone(),
                        tunnels.clone(),
                        stopped.clone(),
                    ));
                }
                Err(_) => break,
            },
            datagram = connection.read_datagram() => match datagram {

                Ok(bytes) => if let Ok(datagram) = decode_datagram(bytes) {
                    shared.handler.handle_datagram(&peer, datagram);
                },
                Err(_) => break,
            },
        }
    }
    let drain = async { while requests.join_next().await.is_some() {} };
    let _ = timeout(shared.drain_timeout, drain).await;
    connection.close(CLOSE_NORMAL, b"shutdown");
}

impl<H: MeshHandler> Shared<H> {
    fn is_control_plane(&self, peer: &MeshPeer) -> bool {
        match peer.role {
            Some(role) => role == MeshRole::ControlPlane,
            None => !self.role_required,
        }
    }

    async fn open_live_view(
        &self,
        peer: &MeshPeer,
        open: MeshLiveViewOpen,
    ) -> Result<Box<dyn LiveViewIo>, VantaError> {
        if peer.certificate.is_none() || !self.is_control_plane(peer) {
            return Err(VantaError::new(
                ErrorCode::AuthFailed,
                "only the control plane may open live views",
            ));
        }
        self.handler.open_live_view(peer, open).await
    }

    async fn answer(
        &self,
        peer: &MeshPeer,
        request: MeshRequest,
    ) -> Result<MeshResponse, VantaError> {
        if request.needs_control_plane() && !self.is_control_plane(peer) {
            return Err(VantaError::new(
                ErrorCode::AuthFailed,
                "only the control plane may run commands or manage sessions",
            ));
        }
        match request {
            MeshRequest::CreateSession(request) => self.handler.create_session(peer, request).await,
            MeshRequest::CloseSession(request) => self.handler.close_session(peer, request).await,
            request => self.handler.handle_request(peer, request).await,
        }
    }
}

async fn serve_stream<H: MeshHandler>(
    (mut send, mut recv): (SendStream, RecvStream),
    shared: Arc<Shared<H>>,
    peer: MeshPeer,
    tunnels: Arc<Semaphore>,
    mut stopped: watch::Receiver<bool>,
) {
    let result = match timeout(shared.io_timeout, read_frame(&mut recv)).await {
        Ok(Ok(MeshFrame::Request(request))) => shared.answer(&peer, request).await,
        Ok(Ok(MeshFrame::LiveView(MeshLiveViewFrame::Open(open)))) => {
            let opened = match tunnels.try_acquire() {
                Ok(permit) => shared
                    .open_live_view(&peer, open)
                    .await
                    .map(|io| (io, permit)),
                Err(_) => Err(VantaError::new(
                    ErrorCode::LimitExceeded,
                    "too many live views on this connection",
                )),
            };
            match opened {
                Ok((io, _permit)) => {
                    tokio::select! {
                        () = wait_stop(&mut stopped) => {}
                        () = serve_tunnel(send, recv, io, shared.io_timeout) => {}
                    }
                    return;
                }
                Err(error) => Err(error),
            }
        }
        Ok(Ok(_)) => Err(FrameError::Malformed("expected a request frame").into()),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(VantaError::new(
            ErrorCode::Timeout,
            "request not received in time",
        )),
    };
    let response = MeshFrame::Response(result.unwrap_or_else(MeshResponse::Error));
    let encoded = response
        .encode()
        .or_else(|error| MeshFrame::Response(MeshResponse::Error(error.into())).encode());
    let Ok(encoded) = encoded else { return };
    let deliver = async {
        if send.write_all(&encoded).await.is_ok() && send.finish().is_ok() {
            let _ = send.stopped().await;
        }
    };
    if timeout(shared.io_timeout, deliver).await.is_err() {
        let _ = send.reset(CLOSE_NORMAL);
    }
}

async fn serve_tunnel(
    mut send: SendStream,
    recv: RecvStream,
    mut io: Box<dyn LiveViewIo>,
    io_timeout: Duration,
) {
    let Ok(opened) = MeshFrame::LiveView(MeshLiveViewFrame::Opened).encode() else {
        return;
    };
    if !matches!(
        timeout(io_timeout, send.write_all(&opened)).await,
        Ok(Ok(()))
    ) {
        return;
    }
    let mut stream = tokio::io::join(recv, send);
    let _ = tokio::io::copy_bidirectional(&mut stream, &mut io).await;
}
