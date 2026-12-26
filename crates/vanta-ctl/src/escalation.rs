use crate::ControlPlane;
use crate::control::now_ms;
use crate::sessions::{SessionView, is_live, new_session_id};
use serde::Serialize;
use vanta_proto::{ControlMode, EngineKind, ErrorCode, SessionConfig, SessionState, VantaError};
use vanta_sched_core::{Event as FsmEvent, Session as Fsm};
use vanta_store::SessionRecord;
use vanta_telemetry::Event;

#[derive(Debug, Clone, Serialize)]
pub struct EscalatedSession {
    #[serde(flatten)]
    pub view: SessionView,
    pub escalated_from: String,
}

impl ControlPlane {
    pub async fn escalate_session(&self, id: &str) -> Result<EscalatedSession, VantaError> {
        let id = id.to_owned();

        self.detached(async move |ctl| ctl.run_escalation(&id).await)
            .await
    }

    async fn run_escalation(&self, id: &str) -> Result<EscalatedSession, VantaError> {
        let _active = self.begin_activity(&self.live_session(id)?);
        let (mut fsm, source) = self.begin_escalation(id)?;
        let target_id = new_session_id();

        let _preparing = self.prepare(&target_id);
        let moved = async {
            self.build_target(&mut fsm, &source, &target_id).await?;
            fsm.apply(FsmEvent::EscalationVerified)?;
            self.complete_escalation(&fsm, &source, &target_id)
        }
        .await;
        match moved {
            Ok(target) => {
                self.stop_browser(&source).await;
                Ok(EscalatedSession {
                    view: self.view(target)?,
                    escalated_from: source.id,
                })
            }
            Err(error) => {
                tracing::warn!(session = id, %error, "escalation rolled back");
                self.abort_escalation(&source.id, &target_id).await?;
                Err(error)
            }
        }
    }

    fn begin_escalation(&self, id: &str) -> Result<(Fsm, SessionRecord), VantaError> {
        let _transition = self.transitions.lock();
        let source = self.live_session(id)?;
        if source.engine != EngineKind::BloodBrowser {
            return Err(VantaError::unsupported(
                source.engine,
                "escalation to chrome",
            ));
        }
        if !matches!(source.state, SessionState::Ready | SessionState::Active) {
            return Err(VantaError::new(
                ErrorCode::NotReady,
                format!("session '{id}' cannot escalate while {:?}", source.state),
            ));
        }
        let mut fsm = Fsm::cold(source.engine, source.render_mode, source.read_only);
        for event in [
            FsmEvent::NodeAssigned,
            FsmEvent::BootVerified,
            FsmEvent::Attach,
            FsmEvent::Escalate,
        ] {
            fsm.apply(event)?;
        }
        self.set_state(&source, fsm.state())?;
        Ok((fsm, source))
    }

    async fn build_target(
        &self,
        fsm: &mut Fsm,
        source: &SessionRecord,
        target_id: &str,
    ) -> Result<(), VantaError> {
        let live = self.export_state(source).await?;
        let config = SessionConfig {
            engine: EngineKind::Chrome,
            ..source.config.clone()
        };
        let target = self.place_escalation_target(target_id, config)?;
        let _active = self.begin_activity(&target);
        self.boot_or_fail(&target).await?;
        fsm.apply(FsmEvent::EscalationTargetReady)?;

        self.fill(&target, &live).await?;
        fsm.apply(FsmEvent::EscalationHydrated)?;
        self.verify_page(&target).await?;
        let current = self.session(&source.id)?;
        let carry_explicit = self.explicit_takeovers.lock().contains(&source.id);
        if current.control_mode == ControlMode::ReadOnlyLocked {
            self.control_on_node(&target, "read_only").await?;
        } else if carry_explicit {
            self.control_on_node(&target, "takeover").await?;
        }
        Ok(())
    }

    fn complete_escalation(
        &self,
        fsm: &Fsm,
        source: &SessionRecord,
        target_id: &str,
    ) -> Result<SessionRecord, VantaError> {
        let _transition = self.transitions.lock();
        let source = self.session(&source.id)?;
        let mut target = self.session(target_id)?;
        if source.state != SessionState::Escalating || !is_live(target.state) {
            return Err(VantaError::new(
                ErrorCode::NotReady,
                "the session was closed while it was escalating",
            ));
        }
        if let Some(name) = source
            .profile_name
            .as_deref()
            .filter(|_| Self::writes_profile(&source))
        {
            self.store
                .release_profile_lease(name, &source.id, source.fencing_token)?;
            target.fencing_token = self.lease_for_session(name, &target)?;

            let mut versions = self.profile_versions.lock();
            if let Some(base) = versions.get(&source.id).copied() {
                versions.insert(target.id.clone(), base);
            }
        }
        let before = target.state;
        target.engine = fsm.engine();
        target.state = fsm.state();
        let carry_explicit = self.explicit_takeovers.lock().contains(&source.id);
        target.control_mode = if source.control_mode == ControlMode::ReadOnlyLocked {
            ControlMode::ReadOnlyLocked
        } else if carry_explicit {
            ControlMode::HumanControl
        } else {
            ControlMode::AgentActive
        };

        target.read_only = source.read_only;
        target.config.read_only_default = source.config.read_only_default;
        target.updated_at_ms = now_ms();
        self.store.upsert_session(&target)?;
        if carry_explicit && target.control_mode == ControlMode::HumanControl {
            self.mark_explicit_takeover(&target.id)?;
        }
        self.telemetry.publish(Event::lifecycle_transition(
            &target.id,
            before,
            target.state,
        ));
        self.finish_session(&source, SessionState::Closed)?;
        Ok(target)
    }

    async fn abort_escalation(&self, source_id: &str, target_id: &str) -> Result<(), VantaError> {
        {
            let _transition = self.transitions.lock();
            let source = self.session(source_id)?;
            if source.state == SessionState::Escalating {
                self.set_state(&source, SessionState::Active)?;
            }
        }
        let Some(target) = self.store.get_session(target_id)? else {
            return Ok(());
        };
        self.stop_browser(&target).await;
        let _transition = self.transitions.lock();
        let target = self.session(target_id)?;
        if is_live(target.state) {
            self.finish_session(&target, SessionState::Failed)?;
        }
        Ok(())
    }
}
