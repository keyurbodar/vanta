use crate::frame::MeshFrame;
use crate::protocol::{
    CloseSessionMeshRequest, CreateSessionMeshRequest, HeartbeatAck, MeshDatagram,
    MeshLiveViewFrame, MeshLiveViewOpen, MeshRequest, MeshResponse, NodeHeartbeat, NodeRegistered,
    ProfileDeltaAck, ProfileDeltaChunk, ProfileDeltaPull,
};
use crate::tls::{NodeIdentity, PeerTrust, client_tls, tls_error};
use crate::transport::{
    CLOSE_NORMAL, connection_error, decode_datagram, read_frame, send_datagram, transport_config,
    transport_failed,
};
use crate::tunnel::LiveViewTunnel;
use quinn::crypto::rustls::QuicClientConfig;
use quinn::{Connection, Endpoint, WriteError};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::timeout;
use vanta_proto::{CommandRequest, CommandResponse, ErrorCode, NodeInfo, VantaError};

const EXEC_TIMEOUT_GRACE: Duration = Duration::from_secs(5);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug)]
pub struct MeshClientConfig {
    pub server_addr: SocketAddr,

    pub server_name: String,
    pub trust: PeerTrust,

    pub identity: Option<NodeIdentity>,
    pub connect_timeout: Duration,

    pub rpc_timeout: Duration,
    pub idle_timeout: Duration,
    pub keep_alive: Duration,
}

impl MeshClientConfig {
    pub fn new(server_addr: SocketAddr, server_name: impl Into<String>, trust: PeerTrust) -> Self {
        Self {
            server_addr,
            server_name: server_name.into(),
            trust,
            identity: None,
            connect_timeout: Duration::from_secs(10),
            rpc_timeout: Duration::from_secs(60),
            idle_timeout: Duration::from_secs(30),
            keep_alive: Duration::from_secs(10),
        }
    }

    pub fn with_identity(mut self, identity: NodeIdentity) -> Self {
        self.identity = Some(identity);
        self
    }
}

#[derive(Debug, Clone)]
pub struct MeshClient {
    endpoint: Endpoint,
    connection: Connection,
    rpc_timeout: Duration,
}

impl MeshClient {
    pub async fn connect(config: MeshClientConfig) -> Result<Self, VantaError> {
        let tls = client_tls(&config.trust, config.identity.as_ref())?;
        let crypto = QuicClientConfig::try_from(tls)
            .map_err(|e| tls_error("TLS config unusable for QUIC", e))?;
        let mut quic = quinn::ClientConfig::new(Arc::new(crypto));
        quic.transport_config(Arc::new(transport_config(
            config.idle_timeout,
            0,
            Some(config.keep_alive),
        )?));
        let bind_addr: SocketAddr = if config.server_addr.is_ipv4() {
            (Ipv4Addr::UNSPECIFIED, 0).into()
        } else {
            (Ipv6Addr::UNSPECIFIED, 0).into()
        };
        let endpoint = Endpoint::client(bind_addr)
            .map_err(|e| transport_failed("cannot open client socket", e))?;
        let connecting = endpoint
            .connect_with(quic, config.server_addr, &config.server_name)
            .map_err(|e| {
                VantaError::with_detail(
                    ErrorCode::InvalidArgument,
                    "invalid mesh server address",
                    e.to_string(),
                )
            })?;
        let connection = timeout(config.connect_timeout, connecting)
            .await
            .map_err(|_| VantaError::new(ErrorCode::Timeout, "mesh connect timed out"))?
            .map_err(connection_error)?;
        Ok(Self {
            endpoint,
            connection,
            rpc_timeout: config.rpc_timeout,
        })
    }

    pub async fn request(&self, request: MeshRequest) -> Result<MeshResponse, VantaError> {
        let limit = match &request {
            MeshRequest::ExecCommand(command) if command.timeout_ms > 0 => {
                Duration::from_millis(command.timeout_ms).saturating_add(EXEC_TIMEOUT_GRACE)
            }
            _ => self.rpc_timeout,
        };
        let encoded = MeshFrame::Request(request).encode()?;
        let exchange = async {
            let (mut send, mut recv) = self.connection.open_bi().await.map_err(connection_error)?;
            match send.write_all(&encoded).await {
                Ok(()) => {
                    let _ = send.finish();
                }

                Err(WriteError::Stopped(_)) => {}
                Err(WriteError::ConnectionLost(e)) => return Err(connection_error(e)),
                Err(e) => return Err(transport_failed("mesh stream write failed", e)),
            }
            read_frame(&mut recv).await
        };
        let frame = timeout(limit, exchange)
            .await
            .map_err(|_| VantaError::new(ErrorCode::Timeout, "mesh request timed out"))??;
        match frame {
            MeshFrame::Response(MeshResponse::Error(error)) => Err(error),
            MeshFrame::Response(response) => Ok(response),
            _ => Err(unexpected_response()),
        }
    }

    pub async fn exec_command(
        &self,
        command: CommandRequest,
    ) -> Result<CommandResponse, VantaError> {
        match self.request(MeshRequest::ExecCommand(command)).await? {
            MeshResponse::ExecCommand(response) => Ok(response),
            _ => Err(unexpected_response()),
        }
    }

    pub async fn create_session(
        &self,
        request: CreateSessionMeshRequest,
    ) -> Result<bool, VantaError> {
        let sid = request.session_id.clone();
        match self.request(MeshRequest::CreateSession(request)).await? {
            MeshResponse::SessionCreated { session_id, ready } if session_id == sid => Ok(ready),
            _ => Err(unexpected_response()),
        }
    }

    pub async fn close_session(&self, request: CloseSessionMeshRequest) -> Result<(), VantaError> {
        let sid = request.session_id.clone();
        match self.request(MeshRequest::CloseSession(request)).await? {
            MeshResponse::SessionClosed { session_id } if session_id == sid => Ok(()),
            _ => Err(unexpected_response()),
        }
    }

    pub async fn open_live_view_tunnel(
        &self,
        open: MeshLiveViewOpen,
    ) -> Result<LiveViewTunnel, VantaError> {
        let encoded = MeshFrame::LiveView(MeshLiveViewFrame::Open(open)).encode()?;
        let exchange = async {
            let (mut send, mut recv) = self.connection.open_bi().await.map_err(connection_error)?;
            match send.write_all(&encoded).await {
                Ok(()) | Err(WriteError::Stopped(_)) => {}
                Err(WriteError::ConnectionLost(e)) => return Err(connection_error(e)),
                Err(e) => return Err(transport_failed("mesh stream write failed", e)),
            }
            match read_frame(&mut recv).await? {
                MeshFrame::LiveView(MeshLiveViewFrame::Opened) => {
                    Ok(LiveViewTunnel::new(recv, send, self.clone()))
                }
                MeshFrame::Response(MeshResponse::Error(error)) => Err(error),
                _ => Err(unexpected_response()),
            }
        };
        timeout(self.rpc_timeout, exchange)
            .await
            .map_err(|_| VantaError::new(ErrorCode::Timeout, "live view tunnel timed out"))?
    }

    pub fn is_closed(&self) -> bool {
        self.connection.close_reason().is_some()
    }

    pub async fn register_node(&self, node: NodeInfo) -> Result<NodeRegistered, VantaError> {
        match self.request(MeshRequest::RegisterNode(node)).await? {
            MeshResponse::RegisterNode(response) => Ok(response),
            _ => Err(unexpected_response()),
        }
    }

    pub async fn heartbeat(&self, heartbeat: NodeHeartbeat) -> Result<HeartbeatAck, VantaError> {
        match self.request(MeshRequest::Heartbeat(heartbeat)).await? {
            MeshResponse::Heartbeat(response) => Ok(response),
            _ => Err(unexpected_response()),
        }
    }

    pub async fn push_profile_delta(
        &self,
        chunk: ProfileDeltaChunk,
    ) -> Result<ProfileDeltaAck, VantaError> {
        match self.request(MeshRequest::PushProfileDelta(chunk)).await? {
            MeshResponse::PushProfileDelta(response) => Ok(response),
            _ => Err(unexpected_response()),
        }
    }

    pub async fn pull_profile_delta(
        &self,
        pull: ProfileDeltaPull,
    ) -> Result<ProfileDeltaChunk, VantaError> {
        match self.request(MeshRequest::PullProfileDelta(pull)).await? {
            MeshResponse::PullProfileDelta(response) => Ok(response),
            _ => Err(unexpected_response()),
        }
    }

    pub fn max_datagram_size(&self) -> Option<usize> {
        self.connection.max_datagram_size()
    }

    pub fn send_datagram(&self, datagram: MeshDatagram) -> Result<(), VantaError> {
        send_datagram(&self.connection, datagram)
    }

    pub async fn read_datagram(&self) -> Result<MeshDatagram, VantaError> {
        let bytes = self
            .connection
            .read_datagram()
            .await
            .map_err(connection_error)?;
        decode_datagram(bytes)
    }

    pub async fn close(self) {
        self.connection.close(CLOSE_NORMAL, b"client closed");
        let _ = timeout(CLOSE_TIMEOUT, self.endpoint.wait_idle()).await;
    }
}

fn unexpected_response() -> VantaError {
    VantaError::new(
        ErrorCode::TransportFailed,
        "server answered with the wrong frame kind",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ClientAuth, MeshHandler, MeshPeer, MeshServer, MeshServerConfig};

    struct AckHeartbeats;

    impl MeshHandler for AckHeartbeats {
        async fn handle_request(
            &self,
            _peer: &MeshPeer,
            request: MeshRequest,
        ) -> Result<MeshResponse, VantaError> {
            match request {
                MeshRequest::Heartbeat(h) => {
                    Ok(MeshResponse::Heartbeat(HeartbeatAck { seq: h.seq }))
                }
                _ => Err(VantaError::new(ErrorCode::NotFound, "unsupported")),
            }
        }
    }

    #[tokio::test]
    async fn server_answers_malformed_streams_and_keeps_the_connection() {
        let identity = NodeIdentity::self_signed(&["localhost"]).unwrap();
        let trust = PeerTrust::Pinned(vec![identity.cert_der()]);
        let bind = (Ipv4Addr::LOCALHOST, 0).into();
        let config = MeshServerConfig::new(bind, identity, ClientAuth::Anonymous);
        let server = MeshServer::bind(config, AckHeartbeats).unwrap();
        let config = MeshClientConfig::new(server.local_addr(), "localhost", trust);
        let client = MeshClient::connect(config).await.unwrap();

        let response = MeshFrame::Response(MeshResponse::Heartbeat(HeartbeatAck { seq: 1 }));
        let cases: [(&[u8], ErrorCode); 6] = [
            (&[], ErrorCode::InvalidArgument),
            (&[0, 0], ErrorCode::InvalidArgument),
            (&[0xff; 4], ErrorCode::LimitExceeded),
            (&[0, 0, 0, 9, 1, b'{'], ErrorCode::InvalidArgument),
            (&[0, 0, 0, 1, 1, 2, 3], ErrorCode::InvalidArgument),
            (&response.encode().unwrap(), ErrorCode::InvalidArgument),
        ];
        for (bytes, expected) in cases {
            let (mut send, mut recv) = client.connection.open_bi().await.unwrap();
            send.write_all(bytes).await.unwrap();
            send.finish().unwrap();
            match read_frame(&mut recv).await.unwrap() {
                MeshFrame::Response(MeshResponse::Error(e)) => assert_eq!(e.code, expected),
                other => panic!("{bytes:?} got {other:?}"),
            }
        }
        client
            .connection
            .send_datagram(vec![0xff; 9].into())
            .unwrap();
        let heartbeat = NodeHeartbeat {
            node_id: "n".into(),
            seq: 5,
            sent_at_ms: 0,
            health: vanta_proto::NodeHealth::Healthy,
            free_ram_mb: 0,
            active_sessions: 0,
            warm_chrome_slots: 0,
        };
        assert_eq!(client.heartbeat(heartbeat).await.unwrap().seq, 5);
    }
}
