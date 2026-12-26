use crate::ControlPlane;
use crate::config::ControlPlaneConfig;
use crate::control::now_ms;
use crate::error::invalid;
use crate::nodes::{HTTPS_SCHEME, NodeHeartbeatRequest, RegisterNodeRequest, http_endpoint};
use parking_lot::Mutex;
use rustls::client::verify_server_name;
use rustls::pki_types::ServerName;
use rustls::server::ParsedCertificate;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use vanta_mesh::{
    ClientAuth, CloseSessionMeshRequest, CreateSessionMeshRequest, HeartbeatAck, LiveViewIo,
    LiveViewTunnel, MeshCa, MeshClient, MeshClientConfig, MeshDatagram, MeshHandler,
    MeshLiveViewOpen, MeshPeer, MeshRequest, MeshResponse, MeshServer, MeshServerConfig,
    NodeHeartbeat, NodeIdentity, NodeRegistered, PeerTrust,
};
use vanta_proto::{CommandRequest, CommandResponse, ErrorCode, NodeInfo, VantaError};
use vanta_store::{HbStore, NodeRecord, SessionRecord};

const CA_VAULT_ENTRY: &str = "vanta-ctl:mesh-ca";

const HTTP_ENDPOINT_TAG: &str = "http-endpoint=";
const HEARTBEATS_PER_STALE_WINDOW: i64 = 4;

#[derive(Serialize, Deserialize)]
struct StoredCa {
    cert_pem: String,
    key_pem: String,
}

pub(crate) struct MeshLinks {
    pub(crate) ca: MeshCa,
    identity: NodeIdentity,
    clients: Mutex<HashMap<String, Link>>,
    connect_timeout: Duration,
}

struct Link {
    endpoint: String,
    client: MeshClient,
}

impl MeshLinks {
    pub(crate) fn load(store: &HbStore, config: &ControlPlaneConfig) -> Result<Self, VantaError> {
        let key = &config.vault_key;
        let ca = match store.get_vault_secret(CA_VAULT_ENTRY, key) {
            Ok(secret) => {
                let stored: StoredCa = serde_json::from_slice(&secret).map_err(json_error)?;
                MeshCa::from_pem(&stored.cert_pem, &stored.key_pem)?
            }
            Err(error) if error.code == ErrorCode::NotFound => {
                let ca = MeshCa::generate("Vanta mesh CA")?;
                let stored = serde_json::to_vec(&StoredCa {
                    cert_pem: ca.cert_pem().to_owned(),
                    key_pem: ca.key_pem(),
                })
                .map_err(json_error)?;
                store.put_vault_secret(CA_VAULT_ENTRY, &stored, key)?;
                ca
            }
            Err(error) => return Err(error),
        };
        let mut all_names = vec!["vanta-ctl"];
        all_names.extend(config.mesh_names.iter().map(String::as_str));
        Ok(Self {
            identity: ca.issue_ctl_cert(&all_names)?,
            ca,
            clients: Mutex::new(HashMap::new()),
            connect_timeout: config.mesh_connect_timeout,
        })
    }

    fn trust(&self) -> PeerTrust {
        PeerTrust::Ca(vec![self.ca.cert_der()])
    }

    fn own_identity(&self) -> Result<NodeIdentity, VantaError> {
        NodeIdentity::from_pem(self.identity.cert_pem(), self.identity.key_pem())
    }

    pub(crate) fn forget(&self, node_id: &str) {
        self.clients.lock().remove(node_id);
    }

    pub(crate) async fn exec(
        &self,
        node: &NodeRecord,
        request: CommandRequest,
        repeatable: bool,
    ) -> Result<CommandResponse, VantaError> {
        let (client, reused) = self.client(node).await?;
        let error = match client.exec_command(request.clone()).await {
            Ok(response) => return Ok(response),
            Err(error) => error,
        };
        if !matches!(error.code, ErrorCode::TransportFailed | ErrorCode::Timeout) {
            return Err(error);
        }
        self.forget(&node.id);
        if !(reused && repeatable && error.code == ErrorCode::TransportFailed) {
            return Err(error);
        }
        let (client, _) = self.client(node).await?;
        client.exec_command(request).await
    }

    pub(crate) async fn create_session(
        &self,
        node: &NodeRecord,
        session: &SessionRecord,
    ) -> Result<Option<bool>, VantaError> {
        let client = match self.client(node).await {
            Ok((client, _)) => client,
            Err(error) => {
                tracing::warn!(node = node.id, %error, "node unreachable: session starts later");
                return Ok(None);
            }
        };
        let request = CreateSessionMeshRequest {
            session_id: session.id.clone(),
            config: session.config.clone(),
            fencing_token: session.fencing_token,
        };
        client.create_session(request).await.map(Some)
    }

    pub(crate) async fn close_session(
        &self,
        node: &NodeRecord,
        session: &SessionRecord,
    ) -> Result<(), VantaError> {
        let (client, _) = self.client(node).await?;
        let request = CloseSessionMeshRequest {
            session_id: session.id.clone(),
            fencing_token: session.fencing_token,
        };
        client.close_session(request).await
    }

    pub(crate) async fn open_live_view(
        &self,
        node: &NodeRecord,
        open: MeshLiveViewOpen,
    ) -> Result<LiveViewTunnel, VantaError> {
        let (client, reused) = self.client(node).await?;
        match client.open_live_view_tunnel(open.clone()).await {
            Err(error) if reused && client.is_closed() => {
                tracing::debug!(node = node.id, %error, "mesh connection was dead");
                self.forget(&node.id);
                let (client, _) = self.client(node).await?;
                client.open_live_view_tunnel(open).await
            }
            outcome => outcome,
        }
    }

    async fn client(&self, node: &NodeRecord) -> Result<(MeshClient, bool), VantaError> {
        if let Some(link) = self.clients.lock().get(&node.id)
            && link.endpoint == node.endpoint
            && !link.client.is_closed()
        {
            return Ok((link.client.clone(), true));
        }
        let addr = resolve(&node.endpoint).await?;
        let mut config =
            MeshClientConfig::new(addr, &node.id, self.trust()).with_identity(self.own_identity()?);
        config.connect_timeout = self.connect_timeout;
        let client = MeshClient::connect(config).await?;
        self.clients.lock().insert(
            node.id.clone(),
            Link {
                endpoint: node.endpoint.clone(),
                client: client.clone(),
            },
        );
        Ok((client, false))
    }

    pub(crate) fn answers_to(&self, name: &str) -> bool {
        certificate_covers(&self.identity.cert_der(), name)
    }
}

fn json_error(error: serde_json::Error) -> VantaError {
    VantaError::with_detail(
        ErrorCode::Internal,
        "stored mesh CA is unreadable",
        error.to_string(),
    )
}

async fn resolve(endpoint: &str) -> Result<SocketAddr, VantaError> {
    let failed = |detail: String| {
        VantaError::with_detail(
            ErrorCode::TransportFailed,
            format!("cannot resolve node endpoint '{endpoint}'"),
            detail,
        )
    };
    tokio::net::lookup_host(endpoint)
        .await
        .map_err(|e| failed(e.to_string()))?
        .next()
        .ok_or_else(|| failed("no addresses".to_owned()))
}

fn certificate_covers(cert: &rustls::pki_types::CertificateDer<'_>, name: &str) -> bool {
    match (
        ParsedCertificate::try_from(cert),
        ServerName::try_from(name),
    ) {
        (Ok(cert), Ok(name)) => verify_server_name(&cert, &name).is_ok(),
        _ => false,
    }
}

pub fn start_mesh_server(
    ctl: Arc<ControlPlane>,
    bind: SocketAddr,
) -> Result<MeshServer, VantaError> {
    let config = MeshServerConfig::new(
        bind,
        ctl.mesh.own_identity()?,
        ClientAuth::Required(ctl.mesh.trust()),
    );
    MeshServer::bind(config, NodeGateway(ctl))
}

struct NodeGateway(Arc<ControlPlane>);

impl NodeGateway {
    fn check_peer(peer: &MeshPeer, node_id: &str) -> Result<(), VantaError> {
        if peer
            .certificate()
            .is_some_and(|cert| certificate_covers(cert, node_id))
        {
            return Ok(());
        }
        Err(VantaError::new(
            ErrorCode::AuthFailed,
            format!("certificate does not belong to node '{node_id}'"),
        ))
    }

    fn register(&self, peer: &MeshPeer, node: NodeInfo) -> Result<NodeRegistered, VantaError> {
        Self::check_peer(peer, &node.id)?;

        let reachable = |endpoint: String| match endpoint.parse::<SocketAddr>() {
            Ok(addr) if addr.ip().is_unspecified() => {
                SocketAddr::new(peer.remote_addr().ip(), addr.port()).to_string()
            }
            _ => endpoint,
        };
        let (http, tags): (Vec<_>, Vec<_>) = node
            .tags
            .into_iter()
            .partition(|tag| tag.starts_with(HTTP_ENDPOINT_TAG));
        let http_endpoint = match http.first() {
            Some(tag) => {
                let endpoint = &tag[HTTP_ENDPOINT_TAG.len()..];
                Some(match endpoint.strip_prefix(HTTPS_SCHEME) {
                    Some(rest) => format!("{HTTPS_SCHEME}{}", reachable(rest.to_owned())),
                    None => reachable(endpoint.to_owned()),
                })
            }

            None => {
                let known = self.0.store.get_node(&node.id)?;
                known.as_ref().and_then(http_endpoint).map(str::to_owned)
            }
        };
        let used = node
            .total_ram_mb
            .checked_sub(node.free_ram_mb)
            .ok_or_else(|| invalid("node reports more free RAM than it has"))?;
        let record = self.0.register_node(RegisterNodeRequest {
            id: node.id,
            name: Some(node.name),
            zone: Some(node.zone),
            endpoint: reachable(node.endpoint),
            http_endpoint,
            health: node.health,
            engines: node.engines,
            supports_headful: node.supports_headful,
            tags,
            ram_total_mb: node.total_ram_mb,
            ram_used_mb: used,
            active_sessions: node.active_sessions,
            warm_chrome_slots: node.warm_chrome_slots,
        })?;
        let interval = self.0.config.node_stale_after_ms / HEARTBEATS_PER_STALE_WINDOW;
        Ok(NodeRegistered {
            node_id: record.id,
            heartbeat_interval_ms: u64::try_from(interval.max(1)).unwrap_or(1),
        })
    }

    fn heartbeat(&self, peer: &MeshPeer, heartbeat: &NodeHeartbeat) -> Result<(), VantaError> {
        Self::check_peer(peer, &heartbeat.node_id)?;
        self.0.node_heartbeat(
            &heartbeat.node_id,
            NodeHeartbeatRequest {
                health: heartbeat.health,
                ram_used_mb: None,
                ram_free_mb: Some(heartbeat.free_ram_mb),
                active_sessions: Some(heartbeat.active_sessions),
                warm_chrome_slots: Some(heartbeat.warm_chrome_slots),
            },
            now_ms(),
        )?;
        Ok(())
    }
}

impl MeshHandler for NodeGateway {
    async fn handle_request(
        &self,
        peer: &MeshPeer,
        request: MeshRequest,
    ) -> Result<MeshResponse, VantaError> {
        match request {
            MeshRequest::RegisterNode(node) => {
                self.register(peer, node).map(MeshResponse::RegisterNode)
            }
            MeshRequest::Heartbeat(heartbeat) => {
                self.heartbeat(peer, &heartbeat)?;
                Ok(MeshResponse::Heartbeat(HeartbeatAck { seq: heartbeat.seq }))
            }
            MeshRequest::ExecCommand(_)
            | MeshRequest::CreateSession(_)
            | MeshRequest::CloseSession(_) => Err(VantaError::new(
                ErrorCode::PolicyDenied,
                "nodes may not run commands on the control plane",
            )),
            MeshRequest::PushProfileDelta(_) | MeshRequest::PullProfileDelta(_) => {
                Err(invalid("this control plane does not sync profile deltas"))
            }
        }
    }

    async fn open_live_view(
        &self,
        _peer: &MeshPeer,
        _open: MeshLiveViewOpen,
    ) -> Result<Box<dyn LiveViewIo>, VantaError> {
        Err(VantaError::new(
            ErrorCode::PolicyDenied,
            "the control plane serves no live views over the mesh",
        ))
    }

    fn handle_datagram(&self, peer: &MeshPeer, datagram: MeshDatagram) {
        if let MeshDatagram::Heartbeat(heartbeat) = datagram
            && let Err(error) = self.heartbeat(peer, &heartbeat)
        {
            tracing::warn!(peer = %peer.remote_addr(), %error, "heartbeat rejected");
        }
    }
}
