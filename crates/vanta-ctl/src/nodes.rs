use crate::ControlPlane;
use crate::control::{now_ms, validate_name};
use crate::error::{invalid, not_found};
use crate::sessions::{is_live, session_ram_mb};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::net::{IpAddr, SocketAddr};
use vanta_mesh::{
    CgroupLimits, CtlTrust, NodeServeOptions, VpsInitConfig, is_reserved_node_name,
    render_bootstrap_script,
};
use vanta_proto::{EngineKind, ErrorCode, NodeHealth, NodeInfo, SessionState, VantaError};
use vanta_store::NodeRecord;
use vanta_telemetry::{Category, Event};

const HEADFUL_TAG: &str = "hb:headful";
const NAME_TAG_PREFIX: &str = "hb:name=";
const HTTP_TAG_PREFIX: &str = "hb:http=";

pub(crate) const HTTPS_SCHEME: &str = "https://";
const NODE_SECRETS_PREFIX: &str = "vanta-ctl:node:";

const DEFAULT_NODE_PORT: u16 = 10_000;

fn healthy() -> NodeHealth {
    NodeHealth::Healthy
}

fn chrome_only() -> Vec<EngineKind> {
    vec![EngineKind::Chrome]
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegisterNodeRequest {
    pub id: String,
    pub name: Option<String>,
    pub zone: Option<String>,

    pub endpoint: String,

    #[serde(default)]
    pub http_endpoint: Option<String>,
    #[serde(default = "healthy")]
    pub health: NodeHealth,
    #[serde(default = "chrome_only")]
    pub engines: Vec<EngineKind>,
    #[serde(default = "yes")]
    pub supports_headful: bool,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(alias = "total_ram_mb")]
    pub ram_total_mb: u64,
    #[serde(default)]
    pub ram_used_mb: u64,
    #[serde(default)]
    pub active_sessions: u32,
    #[serde(default)]
    pub warm_chrome_slots: u32,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeHeartbeatRequest {
    #[serde(default = "healthy")]
    pub health: NodeHealth,
    pub ram_used_mb: Option<u64>,

    #[serde(alias = "free_ram_mb")]
    pub ram_free_mb: Option<u64>,
    pub active_sessions: Option<u32>,
    pub warm_chrome_slots: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BootstrapRequest {
    ssh_target: String,
    #[serde(alias = "node_id")]
    node_name: String,
    zone: String,

    ctl_endpoint: String,
    listen_port: Option<u16>,

    http_bind: Option<SocketAddr>,

    webrtc_public_ip: Option<IpAddr>,

    #[serde(default)]
    headful: bool,
    binary_url: String,
    binary_sha256: String,
    memory_high_percent: Option<u8>,
    memory_max_percent: Option<u8>,
    cpu_quota_percent: Option<u32>,
    tasks_max: Option<u32>,
}

#[derive(Debug, Serialize)]
pub(crate) struct BootstrapScript {
    node_id: String,

    script: String,

    ssh_argv: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct NodeSecrets {
    api_token: String,
    pub(crate) jwt_secret: String,
}

fn random_secret() -> String {
    let half = || uuid::Uuid::new_v4().simple();
    format!("{}{}", half(), half())
}

fn node_secrets_entry(id: &str) -> String {
    format!("{NODE_SECRETS_PREFIX}{id}")
}

impl ControlPlane {
    pub(crate) fn node_secrets(&self, id: &str) -> Result<Option<NodeSecrets>, VantaError> {
        let entry = node_secrets_entry(id);
        match self.store.get_vault_secret(&entry, &self.config.vault_key) {
            Ok(secret) => serde_json::from_slice(&secret).map(Some).map_err(|_| {
                VantaError::new(ErrorCode::Internal, "stored node secrets are unreadable")
            }),
            Err(error) if error.code == ErrorCode::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn ensure_node_secrets(&self, id: &str) -> Result<NodeSecrets, VantaError> {
        let _transition = self.transitions.lock();
        if let Some(known) = self.node_secrets(id)? {
            return Ok(known);
        }
        let secrets = NodeSecrets {
            api_token: random_secret(),
            jwt_secret: random_secret(),
        };
        let encoded = serde_json::to_vec(&secrets)
            .map_err(|_| VantaError::new(ErrorCode::Internal, "cannot encode node secrets"))?;
        self.store
            .put_vault_secret(&node_secrets_entry(id), &encoded, &self.config.vault_key)?;
        Ok(secrets)
    }

    pub fn register_node(&self, request: RegisterNodeRequest) -> Result<NodeRecord, VantaError> {
        self.validate_node_name("node id", &request.id)?;
        validate_endpoint(&request.endpoint)?;
        if request.engines.is_empty() {
            return Err(invalid("a node must offer at least one engine"));
        }
        if request.ram_total_mb == 0 || request.ram_used_mb > request.ram_total_mb {
            return Err(invalid(
                "ram_total_mb must be positive and at least ram_used_mb",
            ));
        }
        let mut tags = request.tags;
        if tags.iter().any(|tag| tag.starts_with("hb:")) {
            return Err(invalid("tags starting with 'hb:' are reserved"));
        }
        if request.supports_headful {
            tags.push(HEADFUL_TAG.to_owned());
        }
        if let Some(name) = request.name.filter(|name| *name != request.id) {
            self.validate_node_name("node name", &name)?;
            tags.push(format!("{NAME_TAG_PREFIX}{name}"));
        }
        if let Some(endpoint) = request.http_endpoint {
            validate_http_endpoint(&endpoint)?;
            tags.push(format!("{HTTP_TAG_PREFIX}{endpoint}"));
        }
        let record = NodeRecord {
            id: request.id,
            zone: request.zone.unwrap_or_else(|| "default".to_owned()),
            endpoint: request.endpoint,
            health: request.health,
            tags,
            engines: request.engines,
            ram_total_mb: request.ram_total_mb,
            ram_used_mb: request.ram_used_mb,
            active_sessions: request.active_sessions,
            last_heartbeat_ms: now_ms(),
        };
        self.store.upsert_node(&record)?;
        self.warm_slots
            .lock()
            .insert(record.id.clone(), request.warm_chrome_slots);
        self.telemetry.publish(Event::new(
            Category::System,
            "node.registered",
            json!({ "node_id": record.id, "zone": record.zone }),
        ));
        Ok(record)
    }

    fn validate_node_name(&self, kind: &str, name: &str) -> Result<(), VantaError> {
        validate_name(kind, name)?;
        if is_reserved_node_name(name) || self.mesh.answers_to(name) {
            return Err(invalid(format!(
                "{kind} '{name}' is reserved for the control plane"
            )));
        }
        Ok(())
    }

    pub fn node_heartbeat(
        &self,
        id: &str,
        heartbeat: NodeHeartbeatRequest,
        at_ms: i64,
    ) -> Result<NodeRecord, VantaError> {
        let node = self
            .store
            .get_node(id)?
            .ok_or_else(|| not_found("node", id))?;
        let used = match (heartbeat.ram_used_mb, heartbeat.ram_free_mb) {
            (Some(_), Some(_)) => {
                return Err(invalid("give either ram_used_mb or ram_free_mb, not both"));
            }
            (Some(used), None) => Some(used).filter(|used| *used <= node.ram_total_mb),
            (None, Some(free)) => node.ram_total_mb.checked_sub(free),
            (None, None) => Some(node.ram_used_mb),
        }
        .ok_or_else(|| invalid("RAM figure exceeds the node's total RAM"))?;
        let active = heartbeat.active_sessions.unwrap_or(node.active_sessions);
        self.store
            .update_node_heartbeat(id, heartbeat.health, used, active, at_ms)?;
        if let Some(slots) = heartbeat.warm_chrome_slots {
            self.warm_slots.lock().insert(id.to_owned(), slots);
        }
        self.node(id)
    }

    pub fn node(&self, id: &str) -> Result<NodeRecord, VantaError> {
        let node = self.store.get_node(id)?;
        node.map(|node| self.with_current_health(node))
            .ok_or_else(|| not_found("node", id))
    }

    pub fn nodes(&self) -> Result<Vec<NodeRecord>, VantaError> {
        let nodes = self.store.list_nodes()?;
        Ok(nodes
            .into_iter()
            .map(|node| self.with_current_health(node))
            .collect())
    }

    fn with_current_health(&self, mut node: NodeRecord) -> NodeRecord {
        if now_ms().saturating_sub(node.last_heartbeat_ms) > self.config.node_stale_after_ms {
            node.health = NodeHealth::Offline;
        }
        node
    }

    pub fn remove_node(&self, id: &str, force: bool) -> Result<(), VantaError> {
        let _transition = self.transitions.lock();
        let hosted = self
            .store
            .list_sessions()?
            .into_iter()
            .filter(|session| {
                session.node_id == id
                    && is_live(session.state)
                    && session.state != SessionState::Hibernated
            })
            .collect::<Vec<_>>();
        if self.store.get_node(id)?.is_none() {
            return Err(not_found("node", id));
        }
        if !hosted.is_empty() && !force {
            return Err(VantaError::new(
                ErrorCode::LeaseConflict,
                format!("node '{id}' still hosts {} session(s)", hosted.len()),
            ));
        }
        for session in &hosted {
            self.finish_session(session, SessionState::Failed)?;
        }
        self.store.delete_node(id)?;
        self.store.delete_vault_secret(&node_secrets_entry(id))?;
        self.warm_slots.lock().remove(id);
        self.mesh.forget(id);
        Ok(())
    }

    pub(crate) fn placement_nodes(&self) -> Result<Vec<NodeInfo>, VantaError> {
        let sessions = self.store.list_sessions()?;
        let warm_slots = self.warm_slots.lock().clone();
        let to_info = |node: NodeRecord| {
            let unreported = sessions.iter().filter(|session| {
                session.node_id == node.id
                    && is_live(session.state)
                    && session.state != SessionState::Hibernated
                    && session.created_at_ms >= node.last_heartbeat_ms
            });
            let (count, ram) = unreported.fold((0u32, 0u64), |(count, ram), session| {
                (
                    count.saturating_add(1),
                    ram.saturating_add(session_ram_mb(session.engine, session.render_mode)),
                )
            });
            let free = node.ram_total_mb.saturating_sub(node.ram_used_mb);
            let name = node
                .tags
                .iter()
                .find_map(|tag| tag.strip_prefix(NAME_TAG_PREFIX))
                .unwrap_or(&node.id)
                .to_owned();
            NodeInfo {
                name,
                supports_headful: node.tags.iter().any(|tag| tag == HEADFUL_TAG),
                warm_chrome_slots: warm_slots
                    .get(&node.id)
                    .map_or(0, |slots| slots.saturating_sub(count)),
                total_ram_mb: node.ram_total_mb,
                free_ram_mb: free.saturating_sub(ram),

                cpu_cores: 0,
                active_sessions: node.active_sessions.saturating_add(count),
                id: node.id,
                zone: node.zone,
                endpoint: node.endpoint,
                health: node.health,
                engines: node.engines,
                tags: node.tags,
                last_heartbeat_ms: node.last_heartbeat_ms,
            }
        };
        Ok(self.nodes()?.into_iter().map(to_info).collect())
    }

    pub(crate) fn bootstrap_script(
        &self,
        request: BootstrapRequest,
    ) -> Result<BootstrapScript, VantaError> {
        self.validate_node_name("node name", &request.node_name)?;
        let ctl_host = validate_endpoint(&request.ctl_endpoint)?;
        if !self.mesh.answers_to(ctl_host) {
            return Err(invalid(format!(
                "the mesh certificate does not cover '{ctl_host}': restart vanta-ctl with --mesh-name {ctl_host}"
            )));
        }
        let defaults = CgroupLimits::default();
        let config = VpsInitConfig {
            identity: self.mesh.ca.issue_node_cert(&[&request.node_name])?,
            ctl_trust: CtlTrust::Ca(self.mesh.ca.cert_pem().to_owned()),
            limits: CgroupLimits {
                memory_high_percent: request
                    .memory_high_percent
                    .unwrap_or(defaults.memory_high_percent),
                memory_max_percent: request
                    .memory_max_percent
                    .unwrap_or(defaults.memory_max_percent),
                cpu_quota_percent: request.cpu_quota_percent.or(defaults.cpu_quota_percent),
                tasks_max: request.tasks_max.unwrap_or(defaults.tasks_max),
            },
            ssh_target: request.ssh_target,
            node_name: request.node_name,
            zone: request.zone,
            ctl_endpoint: request.ctl_endpoint,
            listen_port: request.listen_port.unwrap_or(DEFAULT_NODE_PORT),
            binary_url: request.binary_url,
            binary_sha256: request.binary_sha256,
        };
        let mut options = NodeServeOptions {
            webrtc_public_ip: request.webrtc_public_ip,
            headful: request.headful,
            ..NodeServeOptions::default()
        };
        if let Some(bind) = request.http_bind {
            options.http_bind = bind;
        }
        let ssh_argv = config.ssh_argv()?;

        config.validate()?;
        options.validate()?;
        let secrets = self.ensure_node_secrets(&config.node_name)?;
        options.api_token = Some(secrets.api_token);
        options.jwt_secret = Some(secrets.jwt_secret);
        Ok(BootstrapScript {
            script: render_bootstrap_script(&config, &options)?,
            ssh_argv,
            node_id: config.node_name,
        })
    }

    pub fn issue_node_identity(
        &self,
        node_id: &str,
    ) -> Result<vanta_mesh::NodeIdentity, VantaError> {
        self.validate_node_name("node id", node_id)?;
        self.mesh.ca.issue_node_cert(&[node_id])
    }

    pub fn mesh_ca_pem(&self) -> &str {
        self.mesh.ca.cert_pem()
    }
}

pub(crate) fn http_endpoint(node: &NodeRecord) -> Option<&str> {
    node.tags
        .iter()
        .find_map(|tag| tag.strip_prefix(HTTP_TAG_PREFIX))
}

pub(crate) fn validate_http_endpoint(endpoint: &str) -> Result<(), VantaError> {
    validate_endpoint(endpoint.strip_prefix(HTTPS_SCHEME).unwrap_or(endpoint)).map(drop)
}

pub(crate) fn validate_endpoint(endpoint: &str) -> Result<&str, VantaError> {
    let host = endpoint.rsplit_once(':').and_then(|(host, port)| {
        let port_ok = port.bytes().all(|b| b.is_ascii_digit())
            && port.parse::<u16>().is_ok_and(|port| port != 0);
        let bare = match host.strip_prefix('[') {
            Some(v6) => v6.strip_suffix(']')?,
            None if host.contains(':') => return None,
            None => host,
        };
        let host_ok = !bare.is_empty()
            && bare
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':'));
        (port_ok && host_ok).then_some(bare)
    });
    host.ok_or_else(|| invalid("endpoint must be host:port"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_are_host_and_port() {
        assert_eq!(
            validate_endpoint("a.example.com:1").ok(),
            Some("a.example.com")
        );
        assert_eq!(validate_endpoint("[::1]:10000").ok(), Some("::1"));
        for bad in [
            "a",
            "a:",
            "a:0",
            "a:+1",
            ":1",
            "::1:1",
            "https://a:1",
            "a b:1",
            "a:99999",
        ] {
            assert!(validate_endpoint(bad).is_err(), "{bad}");
        }
    }
}
