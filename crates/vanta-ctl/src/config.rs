use std::sync::Arc;
use std::time::Duration;
use vanta_mcp::McpCommandExecutor;
use vanta_policy::{ActionPolicyConfig, EgressConfig};
use vanta_sched_core::PlacementPolicy;
use vanta_vault::VaultKey;

pub struct ControlPlaneConfig {
    pub token_secret: Vec<u8>,

    pub vault_key: VaultKey,

    pub api_token: Option<String>,

    pub allow_origins: Vec<String>,
    pub session_token_ttl_secs: u64,

    pub node_stale_after_ms: i64,

    pub mesh_names: Vec<String>,
    pub action_policy: ActionPolicyConfig,

    pub egress: EgressConfig,

    pub fetch_private_networks: bool,

    pub mesh_connect_timeout: Duration,
    pub placement: PlacementPolicy,

    pub local_executor: Option<Arc<dyn McpCommandExecutor>>,

    pub local_http_endpoint: Option<String>,

    pub allow_insecure_ws: bool,

    pub node_tls_ca: Option<String>,
}

impl ControlPlaneConfig {
    pub fn new(token_secret: impl Into<Vec<u8>>, vault_key: VaultKey) -> Self {
        Self {
            token_secret: token_secret.into(),
            vault_key,
            api_token: None,
            allow_origins: Vec::new(),
            session_token_ttl_secs: 24 * 60 * 60,
            node_stale_after_ms: 60_000,
            mesh_names: vec!["localhost".to_owned()],
            action_policy: ActionPolicyConfig::default(),
            egress: EgressConfig::default(),
            fetch_private_networks: false,
            mesh_connect_timeout: Duration::from_secs(5),
            placement: PlacementPolicy::default(),
            local_executor: None,
            local_http_endpoint: None,
            allow_insecure_ws: false,
            node_tls_ca: None,
        }
    }
}
