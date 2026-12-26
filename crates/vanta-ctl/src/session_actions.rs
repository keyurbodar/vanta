use crate::ControlPlane;
use crate::control::now_secs;
use crate::error::invalid;
use crate::sessions::{LOCAL_NODE_ID, SessionView, is_live};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use vanta_proto::{CommandRequest, ControlMode, ErrorCode, SessionState, VantaError};
use vanta_sched_core::{Event as FsmEvent, Session as Fsm, ViewerAccess};
use vanta_store::SessionRecord;
use vanta_telemetry::{Category, Event};

const CONTROL_TIMEOUT_MS: u64 = 10_000;

const TAKEOVER_VAULT_PREFIX: &str = "ctl_takeover:";

pub(crate) fn explicit_takeover_vault_key(session_id: &str) -> String {
    format!("{TAKEOVER_VAULT_PREFIX}{session_id}")
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct MintedLink {
    session_id: String,
    url: String,
    read_only: bool,
    expires_at: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MintArgs {
    #[serde(default, alias = "ro")]
    read_only: bool,
    ttl_secs: Option<u64>,
}

pub(crate) fn running_fsm(session: &SessionRecord) -> Result<Fsm, VantaError> {
    if !matches!(session.state, SessionState::Ready | SessionState::Active) {
        return Err(VantaError::new(
            ErrorCode::NotReady,
            format!(
                "session '{}' has no running browser: it is {:?}",
                session.id, session.state
            ),
        ));
    }
    let mut fsm = Fsm::cold(session.engine, session.render_mode, session.read_only);
    for event in [
        FsmEvent::NodeAssigned,
        FsmEvent::BootVerified,
        FsmEvent::Attach,
    ] {
        fsm.apply(event)?;
    }
    Ok(fsm)
}

fn after_takeover(session: &SessionRecord) -> Result<ControlMode, VantaError> {
    let mut fsm = running_fsm(session)?;
    fsm.apply(FsmEvent::TakeControl(ViewerAccess::Writable))?;
    Ok(fsm.control_mode())
}

fn is_locked(session: &SessionRecord) -> bool {
    session.read_only || session.control_mode == ControlMode::ReadOnlyLocked
}

impl ControlPlane {
    pub(crate) fn mint_link(
        &self,
        id: &str,
        args: Map<String, Value>,
    ) -> Result<MintedLink, VantaError> {
        let args: MintArgs = serde_json::from_value(Value::Object(args))
            .map_err(|e| invalid(format!("cannot read link options: {e}")))?;
        let longest = self.config.session_token_ttl_secs;
        let ttl = args.ttl_secs.unwrap_or(longest);
        if !(1..=longest).contains(&ttl) {
            return Err(invalid(format!("ttl_secs must be between 1 and {longest}")));
        }
        let session = self.live_session(id)?;
        let read_only = args.read_only || session.read_only;
        let claims = self.link_claims(&session, read_only, now_secs(), ttl);
        let token = self.signer.sign(&claims)?;
        let flag = if read_only { "ro=1&" } else { "" };
        Ok(MintedLink {
            url: format!("/s/{id}?{flag}t={token}"),
            session_id: session.id,
            read_only,
            expires_at: claims.exp,
        })
    }

    pub(crate) fn mark_explicit_takeover(&self, id: &str) -> Result<(), VantaError> {
        self.store.put_vault_secret(
            &explicit_takeover_vault_key(id),
            &[1],
            &self.config.vault_key,
        )?;
        self.explicit_takeovers.lock().insert(id.to_owned());
        Ok(())
    }

    pub(crate) fn clear_explicit_takeover(&self, id: &str) {
        self.explicit_takeovers.lock().remove(id);
        let _ = self
            .store
            .delete_vault_secret(&explicit_takeover_vault_key(id));
    }

    pub(crate) async fn take_over(&self, id: &str) -> Result<SessionView, VantaError> {
        let id = id.to_owned();
        self.detached(async move |ctl| {
            let _turn = ctl.control_turn(&id).await;
            let session = ctl.live_session(&id)?;
            after_takeover(&session)?;
            ctl.control_on_node(&session, "takeover").await?;
            let session = {
                let _transition = ctl.transitions.lock();
                let session = ctl.live_session(&id)?;
                let mode = after_takeover(&session)?;
                ctl.mark_explicit_takeover(&id)?;
                ctl.set_control_mode(session, mode)?
            };
            ctl.view(session)
        })
        .await
    }

    pub(crate) async fn release_control(&self, id: &str) -> Result<SessionRecord, VantaError> {
        let id = id.to_owned();
        self.detached(async move |ctl| {
            let _turn = ctl.control_turn(&id).await;
            let session = ctl.live_session(&id)?;
            if is_locked(&session) {
                return Ok(session);
            }
            ctl.control_on_node(&session, "release").await?;
            ctl.clear_explicit_takeover(&id);
            ctl.note_release(&id)
        })
        .await
    }

    pub(crate) async fn release_after_viewers(&self, id: &str) -> Result<(), VantaError> {
        let _turn = self.control_turn(id).await;
        if self.explicit_takeovers.lock().contains(id) {
            return Ok(());
        }
        let session = self.session(id)?;
        if !is_live(session.state)
            || session.control_mode != ControlMode::HumanControl
            || self.has_writable_viewer(id)
        {
            return Ok(());
        }
        if let Err(error) = self.control_on_node(&session, "release").await {
            tracing::warn!(session = id, %error, "node not told that control was released");
        }
        self.note_release(id).map(drop)
    }

    pub(crate) async fn lock_read_only(&self, id: &str) -> Result<SessionView, VantaError> {
        let id = id.to_owned();
        self.detached(async move |ctl| {
            let _turn = ctl.control_turn(&id).await;
            let session = ctl.live_session(&id)?;
            if session.state == SessionState::Draining {
                return Err(VantaError::new(
                    ErrorCode::NotReady,
                    format!("session '{id}' is closing"),
                ));
            }
            ctl.control_on_node(&session, "read_only").await?;
            let session = {
                let _transition = ctl.transitions.lock();
                let mut session = ctl.live_session(&id)?;
                session.read_only = true;
                session.config.read_only_default = true;
                ctl.clear_explicit_takeover(&id);
                ctl.set_control_mode(session, ControlMode::ReadOnlyLocked)?
            };

            ctl.cut_viewers(&id);
            ctl.view(session)
        })
        .await
    }

    pub(crate) async fn control_on_node(
        &self,
        session: &SessionRecord,
        action: &str,
    ) -> Result<(), VantaError> {
        let no_browser = session.state == SessionState::Hibernated
            || self.unstarted.lock().contains(&session.id)
            || (session.node_id == LOCAL_NODE_ID && self.config.local_executor.is_none());
        if no_browser {
            return Ok(());
        }
        let request = CommandRequest {
            session_id: Some(session.id.clone()),
            command: "session".to_owned(),
            args_json: json!({ "action": action }).to_string(),
            timeout_ms: CONTROL_TIMEOUT_MS,
        };
        let response = if session.node_id == LOCAL_NODE_ID {
            self.run_on_node(session, request).await?
        } else {
            let node = self.node(&session.node_id)?;
            self.mesh.exec(&node, request, true).await?
        };
        match response.error {
            Some(error) => Err(error),
            None if response.ok => Ok(()),
            None => Err(VantaError::new(
                ErrorCode::Internal,
                format!("the node did not confirm '{action}'"),
            )),
        }
    }

    pub(crate) fn note_viewer_takeover(&self, id: &str) -> Result<(), VantaError> {
        let _transition = self.transitions.lock();
        let session = self.session(id)?;
        let has_browser = matches!(
            session.state,
            SessionState::Booting | SessionState::Ready | SessionState::Active
        );
        if has_browser && !is_locked(&session) && session.control_mode != ControlMode::HumanControl
        {
            self.set_control_mode(session, ControlMode::HumanControl)?;
        }
        Ok(())
    }

    fn note_release(&self, id: &str) -> Result<SessionRecord, VantaError> {
        let _transition = self.transitions.lock();
        let session = self.session(id)?;
        if session.control_mode == ControlMode::HumanControl {
            return self.set_control_mode(session, ControlMode::AgentActive);
        }
        Ok(session)
    }

    fn set_control_mode(
        &self,
        mut session: SessionRecord,
        mode: ControlMode,
    ) -> Result<SessionRecord, VantaError> {
        let before = std::mem::replace(&mut session.control_mode, mode);
        self.store.upsert_session(&session)?;
        self.telemetry.publish(
            Event::new(
                Category::System,
                "session.control_changed",
                json!({ "from": before, "to": mode }),
            )
            .with_session(&session.id),
        );
        Ok(session)
    }
}
