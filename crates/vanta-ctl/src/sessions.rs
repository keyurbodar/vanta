use crate::ControlPlane;
use crate::activity::lease_ttl_ms;
use crate::control::{TOKEN_ISSUER, now_ms, now_secs, validate_name};
use crate::error::{invalid, not_found};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use vanta_proto::{
    CommandRequest, ControlMode, EngineKind, ErrorCode, ProfileMode, RenderMode, SessionConfig,
    SessionState, VantaError, Viewport, engine_caps, require_cap,
};
use vanta_sched_core::{PlacementRequest, place};
use vanta_store::SessionRecord;
use vanta_telemetry::Event;
use vanta_vault::{SessionTokenClaims, TokenSigner};

pub const LOCAL_NODE_ID: &str = "local";

pub(crate) const LIVE_VIEW_SCOPE: &str = "live-view";

const NODE_TOKEN_TTL_SECS: u64 = 5 * 60;
const CLOSE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_VIEWPORT_SIDE: u32 = 16_384;

const MAX_IDLE_TIMEOUT_SECS: u64 = 30 * 24 * 60 * 60;

pub(crate) fn new_session_id() -> String {
    format!("s_{}", uuid::Uuid::new_v4().simple())
}

fn unit_scale() -> f64 {
    1.0
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct ViewportRequest {
    width: u32,
    height: u32,
    #[serde(default = "unit_scale")]
    device_scale_factor: f64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CreateSessionRequest {
    engine: Option<String>,
    render_mode: Option<RenderMode>,
    viewport: Option<ViewportRequest>,
    #[serde(alias = "profile_name", alias = "profile_id")]
    profile: Option<String>,

    profile_mode: Option<ProfileMode>,

    vps_target: Option<String>,
    zone: Option<String>,
    proxy_url: Option<String>,
    user_agent: Option<String>,
    idle_timeout_secs: Option<u64>,
    #[serde(alias = "read_only")]
    read_only_default: Option<bool>,
    stealth: Option<bool>,
}

impl CreateSessionRequest {
    fn into_config(self) -> Result<SessionConfig, VantaError> {
        let defaults = SessionConfig::default();
        let engine = match self.engine {
            None => EngineKind::Chrome,
            Some(name) => EngineKind::parse(&name)
                .ok_or_else(|| invalid(format!("unknown engine '{name}'")))?,
        };
        let viewport = match self.viewport {
            None => defaults.viewport,
            Some(v) => {
                let sides = 1..=MAX_VIEWPORT_SIDE;
                let scale_ok = v.device_scale_factor.is_finite() && v.device_scale_factor > 0.0;
                if !sides.contains(&v.width) || !sides.contains(&v.height) || !scale_ok {
                    return Err(invalid("viewport size or scale is out of range"));
                }
                Viewport {
                    width: v.width,
                    height: v.height,
                    device_scale_factor: v.device_scale_factor,
                }
            }
        };
        if let Some(profile) = &self.profile {
            validate_name("profile name", profile)?;
        }
        let idle_timeout_secs = self.idle_timeout_secs.unwrap_or(defaults.idle_timeout_secs);
        if !(1..=MAX_IDLE_TIMEOUT_SECS).contains(&idle_timeout_secs) {
            return Err(invalid(format!(
                "idle_timeout_secs must be between 1 and {MAX_IDLE_TIMEOUT_SECS}"
            )));
        }
        Ok(SessionConfig {
            engine,
            render_mode: self.render_mode.unwrap_or(defaults.render_mode),
            viewport,
            profile: self.profile,
            profile_mode: self.profile_mode.unwrap_or(defaults.profile_mode),
            vps_target: self.vps_target,
            zone: self.zone,
            proxy_url: self.proxy_url,
            user_agent: self.user_agent,
            idle_timeout_secs,
            read_only_default: self.read_only_default.unwrap_or(defaults.read_only_default),
            stealth: self.stealth.unwrap_or(defaults.stealth),
        })
    }
}

pub(crate) fn redacted(mut session: SessionRecord) -> SessionRecord {
    if let Some(proxy) = &mut session.config.proxy_url
        && let Some(at) = proxy.rfind('@')
    {
        let start = proxy[..at].find("://").map_or(0, |scheme| scheme + 3);
        proxy.replace_range(start..at, "***");
    }
    session
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionView {
    pub session: SessionRecord,
    pub live_view_url: Option<String>,
    pub read_only_url: Option<String>,
}

pub(crate) fn is_live(state: SessionState) -> bool {
    !matches!(state, SessionState::Closed | SessionState::Failed)
}

pub(crate) fn session_ram_mb(engine: EngineKind, mode: RenderMode) -> u64 {
    match (engine, mode) {
        (EngineKind::Chrome | EngineKind::Firefox, RenderMode::Headful) => 1024,
        (EngineKind::Chrome | EngineKind::Firefox, RenderMode::Headless) => 512,
        _ => 128,
    }
}

impl ControlPlane {
    pub async fn create_session(
        &self,
        request: CreateSessionRequest,
    ) -> Result<SessionView, VantaError> {
        let config = request.into_config()?;
        self.detached(async move |ctl| {
            let id = new_session_id();
            let _preparing = config.profile.is_some().then(|| ctl.prepare(&id));
            let session = ctl.place_session(id, config)?;
            let _active = ctl.begin_activity(&session);
            let session = ctl.start_on_node(&session).await?;
            ctl.view(session)
        })
        .await
    }

    pub(crate) async fn ensure_started(&self, session: &SessionRecord) -> Result<(), VantaError> {
        let not_ready = |why: &str| {
            VantaError::new(
                ErrorCode::NotReady,
                format!("session '{}' is {why}: try again shortly", session.id),
            )
        };
        match session.state {
            SessionState::Escalating => return Err(not_ready("moving to chrome")),
            SessionState::Hibernating => return Err(not_ready("going to sleep")),
            SessionState::Hibernated => {
                return Err(VantaError::new(
                    ErrorCode::NotReady,
                    format!("session '{}' is hibernated: resume it first", session.id),
                ));
            }
            _ => {}
        }
        {
            let mut unstarted = self.unstarted.lock();
            let mut preparing = self.preparing.lock();
            if preparing.contains(&session.id) {
                return Err(not_ready("still starting"));
            }
            if !unstarted.remove(&session.id) {
                return Ok(());
            }
            preparing.insert(session.id.clone());
        }
        let session = session.clone();
        self.detached(async move |ctl| {
            let _preparing = ctl.prepare(&session.id);
            ctl.start_on_node(&session).await.map(drop)
        })
        .await
    }

    pub(crate) async fn boot(&self, session: &SessionRecord) -> Result<Option<bool>, VantaError> {
        if session.node_id == LOCAL_NODE_ID {
            return Ok(Some(false));
        }
        let node = self.node(&session.node_id)?;
        self.mesh.create_session(&node, session).await
    }

    async fn start_on_node(&self, session: &SessionRecord) -> Result<SessionRecord, VantaError> {
        let started = match self.boot(session).await {
            Ok(Some(up)) => self
                .hydrate_profile(session, up)
                .await
                .map(|hydrated| Some(up || hydrated)),
            other => other,
        };
        let ready = match started {
            Ok(Some(ready)) => ready,
            Ok(None) => {
                self.unstarted.lock().insert(session.id.clone());
                false
            }
            Err(error) => {
                self.stop_browser(session).await;
                let _transition = self.transitions.lock();
                let current = self.session(&session.id)?;
                if is_live(current.state) {
                    self.finish_session(&current, SessionState::Failed)?;
                }
                return Err(error);
            }
        };
        let current = {
            let _transition = self.transitions.lock();
            let current = self.session(&session.id)?;
            if ready && current.state == SessionState::Booting {
                self.store
                    .update_session_state(&session.id, SessionState::Ready, now_ms())?;
                self.telemetry.publish(Event::lifecycle_transition(
                    &session.id,
                    SessionState::Booting,
                    SessionState::Ready,
                ));
                self.session(&session.id)?
            } else {
                current
            }
        };
        if !is_live(current.state) {
            self.stop_browser(&current).await;
        }
        Ok(current)
    }

    pub(crate) fn place_escalation_target(
        &self,
        id: &str,
        mut config: SessionConfig,
    ) -> Result<SessionRecord, VantaError> {
        config.vps_target = config.vps_target.filter(|node| node != LOCAL_NODE_ID);
        let _transition = self.transitions.lock();
        let node_id = self.choose_node(&config, false)?;
        self.record_session(id.to_owned(), node_id, config, false)
    }

    fn place_session(
        &self,
        id: String,
        config: SessionConfig,
    ) -> Result<SessionRecord, VantaError> {
        let _transition = self.transitions.lock();
        let node_id = self.choose_node(&config, self.config.local_executor.is_some())?;
        let writes_profile =
            config.profile.is_some() && config.profile_mode == ProfileMode::ReadWrite;
        if let Some(profile) = &config.profile {
            if writes_profile {
                self.ensure_profile(profile)?;
            } else {
                self.profile(profile)?;
            }
        }
        self.record_session(id, node_id, config, writes_profile)
    }

    fn record_session(
        &self,
        id: String,
        node_id: String,
        config: SessionConfig,
        lease_profile: bool,
    ) -> Result<SessionRecord, VantaError> {
        let now = now_ms();
        let mut session = SessionRecord {
            id,
            engine: config.engine,
            render_mode: config.render_mode,
            state: SessionState::Allocating,
            node_id,
            profile_name: config.profile.clone(),
            profile_mode: config.profile_mode,
            fencing_token: 0,
            read_only: config.read_only_default,
            control_mode: if config.read_only_default {
                ControlMode::ReadOnlyLocked
            } else {
                ControlMode::AgentActive
            },
            created_at_ms: now,
            updated_at_ms: now,
            config,
        };

        self.store.upsert_session(&session)?;
        if let Some(profile) = session.profile_name.as_deref().filter(|_| lease_profile) {
            match self.lease_for_session(profile, &session) {
                Ok(token) => session.fencing_token = token,
                Err(error) => {
                    self.store.delete_session(&session.id)?;
                    return Err(error);
                }
            }
        }

        session.state = SessionState::Booting;
        self.store.upsert_session(&session)?;
        self.telemetry.publish(Event::lifecycle_transition(
            &session.id,
            SessionState::Allocating,
            SessionState::Booting,
        ));
        Ok(session)
    }

    pub(crate) fn lease_for_session(
        &self,
        profile: &str,
        session: &SessionRecord,
    ) -> Result<u64, VantaError> {
        let ttl = lease_ttl_ms(session);
        self.store
            .acquire_profile_rw_lease(profile, &session.id, now_ms(), ttl)
    }

    pub(crate) fn choose_node(
        &self,
        config: &SessionConfig,
        local: bool,
    ) -> Result<String, VantaError> {
        if config.vps_target.as_deref() == Some(LOCAL_NODE_ID) {
            if !local {
                return Err(VantaError::new(
                    ErrorCode::NotReady,
                    "this control plane does not run local sessions",
                ));
            }
            return local_node(config);
        }
        let ram_mb = session_ram_mb(config.engine, config.render_mode);
        let mut request = PlacementRequest::from_config(config, ram_mb);
        if let Some(profile) = &config.profile {
            request.profile_nodes = self
                .store
                .list_sessions()?
                .into_iter()
                .filter(|session| session.profile_name.as_ref() == Some(profile))
                .map(|session| session.node_id)
                .collect();
        }
        let unconstrained = request.vps_target.is_none() && request.zone.is_none();
        match place(&request, &self.placement_nodes()?, &self.config.placement) {
            Ok(node) => Ok(node.node_id),
            Err(error) if error.code == ErrorCode::LimitExceeded && local && unconstrained => {
                local_node(config)
            }
            Err(error) => Err(error),
        }
    }

    pub fn sessions(&self) -> Result<Vec<SessionRecord>, VantaError> {
        self.store.list_sessions()
    }

    pub(crate) fn redacted_sessions(&self) -> Result<Vec<SessionRecord>, VantaError> {
        Ok(self.sessions()?.into_iter().map(redacted).collect())
    }

    pub fn session(&self, id: &str) -> Result<SessionRecord, VantaError> {
        self.store
            .get_session(id)?
            .ok_or_else(|| not_found("session", id))
    }

    pub fn live_session(&self, id: &str) -> Result<SessionRecord, VantaError> {
        let session = self.session(id)?;
        if is_live(session.state) {
            Ok(session)
        } else {
            Err(VantaError::new(
                ErrorCode::NotFound,
                format!("session '{id}' is closed"),
            ))
        }
    }

    pub(crate) fn view(&self, session: SessionRecord) -> Result<SessionView, VantaError> {
        let links = is_live(session.state)
            .then(|| -> Result<_, VantaError> {
                let id = &session.id;
                let writable = self.sign_link(&session, false)?;
                let read_only = self.sign_link(&session, true)?;
                Ok((
                    format!("/s/{id}?t={writable}"),
                    format!("/s/{id}?ro=1&t={read_only}"),
                ))
            })
            .transpose()?;
        let (live_view_url, read_only_url) = links.unzip();
        Ok(SessionView {
            session: redacted(session),
            live_view_url,
            read_only_url,
        })
    }

    pub(crate) fn sign_link(
        &self,
        session: &SessionRecord,
        read_only: bool,
    ) -> Result<String, VantaError> {
        let ttl = self.config.session_token_ttl_secs;
        self.signer
            .sign(&self.link_claims(session, read_only, now_secs(), ttl))
    }

    pub(crate) fn sign_for_node(
        &self,
        session: &SessionRecord,
        read_only: bool,
    ) -> Result<String, VantaError> {
        match self.node_secrets(&session.node_id)? {
            None => self.sign_link(session, read_only),
            Some(secrets) => TokenSigner::hs256(secrets.jwt_secret.as_bytes())?
                .sign(&self.link_claims(session, read_only, now_secs(), NODE_TOKEN_TTL_SECS)),
        }
    }

    pub(crate) fn link_claims(
        &self,
        session: &SessionRecord,
        read_only: bool,
        iat: u64,
        ttl_secs: u64,
    ) -> SessionTokenClaims {
        SessionTokenClaims {
            sid: session.id.clone(),
            read_only: session.read_only || read_only,
            scope: LIVE_VIEW_SCOPE.to_owned(),
            node_id: session.node_id.clone(),
            exp: iat.saturating_add(ttl_secs),
            iat,
            iss: TOKEN_ISSUER.to_owned(),
        }
    }

    pub async fn close_session(&self, id: &str) -> Result<SessionRecord, VantaError> {
        let id = id.to_owned();
        self.detached(async move |ctl| ctl.run_close(&id).await)
            .await
    }

    async fn run_close(&self, id: &str) -> Result<SessionRecord, VantaError> {
        let session = self.session(id)?;
        if !is_live(session.state) {
            return Ok(session);
        }
        let _active = self.begin_activity(&session);
        let session = {
            let _transition = self.transitions.lock();
            let session = self.session(id)?;
            if !is_live(session.state) {
                return Ok(session);
            }
            self.store
                .update_session_state(id, SessionState::Draining, now_ms())?;
            session
        };
        let live = if Self::writes_profile(&session) {
            let export = tokio::time::timeout(CLOSE_TIMEOUT, self.export_state(&session));
            Some(export.await.unwrap_or_else(|_| {
                Err(VantaError::new(ErrorCode::Timeout, "node did not answer"))
            }))
        } else {
            None
        };
        if session.state != SessionState::Hibernated {
            self.stop_browser(&session).await;
        }
        let _transition = self.transitions.lock();

        let session = self.session(id)?;
        if let Some(live) = live
            && let Err(error) = live.and_then(|live| self.commit_profile(&session, live))
        {
            self.report_unsaved_profile(&session, &error);
        }
        if is_live(session.state) {
            self.finish_session(&session, SessionState::Closed)?;
        }
        self.session(id)
    }

    pub(crate) async fn stop_browser(&self, session: &SessionRecord) {
        let outcome = tokio::time::timeout(CLOSE_TIMEOUT, self.close_on_node(session))
            .await
            .unwrap_or_else(|_| Err(VantaError::new(ErrorCode::Timeout, "node did not answer")));

        if let Err(error) = outcome
            && error.code != ErrorCode::NotFound
        {
            tracing::warn!(session = session.id, node = session.node_id, %error, "browser may still run");
        }
    }

    async fn close_on_node(&self, session: &SessionRecord) -> Result<(), VantaError> {
        if session.node_id != LOCAL_NODE_ID {
            let node = self.node(&session.node_id)?;
            match self.mesh.close_session(&node, session).await {
                Err(error) if error.code == ErrorCode::UnsupportedByEngine => {}
                outcome => return outcome,
            }
        }
        let close = CommandRequest {
            session_id: Some(session.id.clone()),
            command: "close".to_owned(),
            args_json: "{}".to_owned(),
            timeout_ms: u64::try_from(CLOSE_TIMEOUT.as_millis()).unwrap_or(u64::MAX),
        };
        let response = self.run_on_node(session, close).await?;
        response.error.map_or(Ok(()), Err)
    }

    pub(crate) fn finish_session(
        &self,
        session: &SessionRecord,
        state: SessionState,
    ) -> Result<(), VantaError> {
        self.release_lease(session)?;
        self.forget_hibernation(&session.id)?;
        self.unstarted.lock().remove(&session.id);
        self.profile_versions.lock().remove(&session.id);
        self.activity.lock().remove(&session.id);
        self.clear_explicit_takeover(&session.id);
        self.cut_viewers(&session.id);
        self.set_state(session, state)
    }

    pub(crate) fn release_lease(&self, session: &SessionRecord) -> Result<(), VantaError> {
        if let Some(name) = &session.profile_name
            && let Some(profile) = self.store.get_profile_meta(name)?
            && profile.lease_holder_sid.as_deref() == Some(&session.id)
        {
            self.store
                .release_profile_lease(name, &session.id, profile.fencing_token)?;
        }
        Ok(())
    }

    pub(crate) fn set_state(
        &self,
        session: &SessionRecord,
        state: SessionState,
    ) -> Result<(), VantaError> {
        self.store
            .update_session_state(&session.id, state, now_ms())?;
        self.telemetry.publish(Event::lifecycle_transition(
            &session.id,
            session.state,
            state,
        ));
        Ok(())
    }

    pub(crate) fn mark_active(&self, id: &str) -> Result<(), VantaError> {
        let _transition = self.transitions.lock();
        let session = self.session(id)?;

        if matches!(
            session.state,
            SessionState::Booting | SessionState::Ready | SessionState::Active
        ) {
            self.store
                .update_session_state(id, SessionState::Active, now_ms())?;
        }
        Ok(())
    }
}

fn local_node(config: &SessionConfig) -> Result<String, VantaError> {
    if config.render_mode == RenderMode::Headful {
        let supported = engine_caps(config.engine).has_webrtc_headful;
        require_cap(config.engine, "headful", supported)?;
    }
    Ok(LOCAL_NODE_ID.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_credentials_are_cut_out_whole() {
        for (url, shown) in [
            ("http://ann:pw@proxy:8080", "http://***@proxy:8080"),
            ("socks5://ann@proxy:1080", "socks5://***@proxy:1080"),
            ("ann:pw@proxy:8080", "***@proxy:8080"),
            ("http://ann:p/w@x?#@proxy:1", "http://***@proxy:1"),
            ("http://ann:a://b@proxy:1", "http://***@proxy:1"),
            ("http://proxy:8080", "http://proxy:8080"),
        ] {
            let config = SessionConfig {
                proxy_url: Some(url.to_owned()),
                ..SessionConfig::default()
            };
            let session = redacted(SessionRecord {
                id: "s".to_owned(),
                engine: config.engine,
                render_mode: config.render_mode,
                state: SessionState::Ready,
                node_id: "n".to_owned(),
                profile_name: None,
                profile_mode: config.profile_mode,
                fencing_token: 0,
                read_only: false,
                control_mode: ControlMode::AgentActive,
                created_at_ms: 0,
                updated_at_ms: 0,
                config,
            });
            assert_eq!(session.config.proxy_url.as_deref(), Some(shown));
        }
    }
}
