use crate::activity::{Activity, recover_activity, spawn_idle_reaper};
use crate::auth::validate_allow_origins;
use crate::config::ControlPlaneConfig;
use crate::error::invalid;
use crate::hibernation::recover_hibernation;
use crate::mesh::MeshLinks;
use crate::nodes::validate_http_endpoint;
use crate::session_actions::explicit_takeover_vault_key;
use crate::tls::node_tls_config;
use crate::viewers::ViewerGroups;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Weak};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::OwnedMutexGuard;
use vanta_flow_io::Tier0Client;
use vanta_policy::{ActionPolicy, EgressConfig, EgressPolicy};
use vanta_proto::{ControlMode, ErrorCode, SessionState, VantaError};
use vanta_store::HbStore;
use vanta_telemetry::{TelemetryConfig, TelemetrySession};
use vanta_vault::{TokenSigner, TokenVerifier};

pub(crate) const TOKEN_ISSUER: &str = "vanta-ctl";

pub struct ControlPlane {
    pub(crate) store: HbStore,
    pub(crate) config: ControlPlaneConfig,
    pub(crate) policy: ActionPolicy,
    pub(crate) egress: EgressPolicy,

    pub(crate) tier0: Tier0Client,
    pub(crate) signer: TokenSigner,
    pub(crate) verifier: TokenVerifier,
    pub(crate) telemetry: TelemetrySession,
    pub(crate) mesh: MeshLinks,

    pub(crate) transitions: Mutex<()>,

    pub(crate) warm_slots: Mutex<HashMap<String, u32>>,

    pub(crate) unstarted: Mutex<HashSet<String>>,

    pub(crate) preparing: Mutex<HashSet<String>>,

    pub(crate) profile_versions: Mutex<HashMap<String, u64>>,

    pub(crate) activity: Mutex<HashMap<String, Activity>>,
    pub(crate) viewers: ViewerGroups,

    pub(crate) explicit_takeovers: Mutex<HashSet<String>>,

    control_turns: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,

    pub(crate) node_tls: Arc<rustls::ClientConfig>,
    this: Weak<Self>,
}

pub(crate) struct Preparing<'a> {
    ctl: &'a ControlPlane,
    session_id: String,
}

impl Drop for Preparing<'_> {
    fn drop(&mut self) {
        self.ctl.preparing.lock().remove(&self.session_id);
    }
}

impl ControlPlane {
    pub fn new(store: HbStore, config: ControlPlaneConfig) -> Result<Arc<Self>, VantaError> {
        validate_allow_origins(&config.allow_origins)?;
        if config
            .api_token
            .as_ref()
            .is_some_and(|t| t.trim().is_empty())
        {
            return Err(invalid("API token must not be empty"));
        }
        if config.session_token_ttl_secs == 0 {
            return Err(invalid("session token lifetime must not be zero"));
        }
        if let Some(endpoint) = &config.local_http_endpoint {
            validate_http_endpoint(endpoint)?;
        }
        let mesh = MeshLinks::load(&store, &config)?;
        let node_tls = node_tls_config(mesh.ca.cert_der(), config.node_tls_ca.as_deref())?;
        let policy = ActionPolicy::new(&config.action_policy)?;
        let egress = EgressPolicy::new(&config.egress)?;
        let tier0 = Tier0Client::new(EgressPolicy::new(&fetch_egress(&config))?);
        let signer = TokenSigner::hs256(&config.token_secret)?;
        let verifier =
            TokenVerifier::hs256(&config.token_secret)?.with_expected_issuer(TOKEN_ISSUER);
        let (unstarted, explicit_takeovers) = recover_sessions(&store)?;
        let activity = recover_activity(&store)?;
        let ctl = Arc::new_cyclic(|this| Self {
            policy,
            egress,
            tier0,
            signer,
            verifier,
            telemetry: TelemetrySession::new(TelemetryConfig::default()),
            mesh,
            transitions: Mutex::new(()),
            warm_slots: Mutex::new(HashMap::new()),
            unstarted: Mutex::new(unstarted),
            preparing: Mutex::new(HashSet::new()),
            profile_versions: Mutex::new(HashMap::new()),
            activity: Mutex::new(activity),
            viewers: ViewerGroups::default(),
            explicit_takeovers: Mutex::new(explicit_takeovers),
            control_turns: Mutex::new(HashMap::new()),
            node_tls,
            this: this.clone(),
            store,
            config,
        });
        spawn_idle_reaper(&ctl);
        Ok(ctl)
    }

    pub fn store(&self) -> &HbStore {
        &self.store
    }

    pub fn telemetry(&self) -> &TelemetrySession {
        &self.telemetry
    }

    pub(crate) async fn detached<T, F>(
        &self,
        work: impl FnOnce(Arc<Self>) -> F,
    ) -> Result<T, VantaError>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, VantaError>> + Send + 'static,
    {
        let ctl = self
            .this
            .upgrade()
            .ok_or_else(|| VantaError::new(ErrorCode::NotReady, "the control plane is stopping"))?;
        tokio::spawn(work(ctl)).await.unwrap_or_else(|error| {
            Err(VantaError::with_detail(
                ErrorCode::Internal,
                "background work failed",
                error.to_string(),
            ))
        })
    }

    pub(crate) async fn control_turn(&self, session_id: &str) -> OwnedMutexGuard<()> {
        let turn = {
            let mut turns = self.control_turns.lock();
            turns.retain(|_, turn| Arc::strong_count(turn) > 1);
            turns.entry(session_id.to_owned()).or_default().clone()
        };
        turn.lock_owned().await
    }

    pub(crate) fn prepare(&self, session_id: &str) -> Preparing<'_> {
        self.preparing.lock().insert(session_id.to_owned());
        Preparing {
            ctl: self,
            session_id: session_id.to_owned(),
        }
    }
}

fn fetch_egress(config: &ControlPlaneConfig) -> EgressConfig {
    let mut egress = config.egress.clone();
    egress.allow_private_networks &= config.fetch_private_networks;
    egress.allow_metadata = false;
    egress
        .block
        .extend(config.action_policy.denied_domains.iter().cloned());
    if egress.allow.is_none() {
        egress
            .allow
            .clone_from(&config.action_policy.allowed_domains);
    }
    egress
}

fn recover_sessions(store: &HbStore) -> Result<(HashSet<String>, HashSet<String>), VantaError> {
    let mut unstarted = HashSet::new();
    let mut explicit_takeovers = HashSet::new();
    let vault_names = store.list_vault_names()?;
    for mut session in store.list_sessions()? {
        if recover_hibernation(store, &session, &vault_names)? {
            continue;
        }
        let is_live = matches!(
            session.state,
            SessionState::Booting
                | SessionState::Ready
                | SessionState::Active
                | SessionState::Escalating
        );
        if is_live && session.control_mode == ControlMode::HumanControl {
            if vault_names.contains(&explicit_takeover_vault_key(&session.id)) {
                explicit_takeovers.insert(session.id.clone());
            } else {
                session.control_mode = ControlMode::AgentActive;
                session.updated_at_ms = now_ms();
                store.upsert_session(&session)?;
            }
        }
        match session.state {
            SessionState::Escalating => {
                store.update_session_state(&session.id, SessionState::Active, now_ms())?;
            }
            SessionState::Booting => {
                unstarted.insert(session.id);
            }
            _ => {}
        }
    }
    Ok((unstarted, explicit_takeovers))
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub(crate) fn validate_name(kind: &str, name: &str) -> Result<(), VantaError> {
    let plain = name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name.len() <= 63
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if plain {
        Ok(())
    } else {
        Err(invalid(format!(
            "{kind} must be 1-63 letters, digits, '-', '_' or '.', starting with a letter or digit"
        )))
    }
}
