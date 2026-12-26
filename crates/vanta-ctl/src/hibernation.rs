use crate::ControlPlane;
use crate::control::{Preparing, now_ms};
use crate::session_actions::running_fsm;
use crate::sessions::SessionView;
use serde::{Deserialize, Serialize};
use vanta_proto::{ErrorCode, PortableSessionState, SessionState, VantaError};
use vanta_sched_core::{Event as FsmEvent, Session as Fsm};
use vanta_store::{HbStore, SessionRecord};
use vanta_telemetry::Event;

const VAULT_PREFIX: &str = "vanta-ctl:hibernated:";

#[derive(Serialize, Deserialize)]
struct Hibernated {
    state: PortableSessionState,

    profile_version: Option<u64>,
}

fn vault_entry(id: &str) -> String {
    format!("{VAULT_PREFIX}{id}")
}

pub(crate) fn recover_hibernation(
    store: &HbStore,
    session: &SessionRecord,
    vault_names: &[String],
) -> Result<bool, VantaError> {
    let saved = vault_names.contains(&vault_entry(&session.id));
    let state = match session.state {
        SessionState::Hibernating | SessionState::Booting if saved => SessionState::Hibernated,
        SessionState::Hibernating => SessionState::Active,
        _ => return Ok(false),
    };
    store.update_session_state(&session.id, state, now_ms())?;
    Ok(true)
}

impl ControlPlane {
    pub async fn hibernate_session(&self, id: &str) -> Result<SessionView, VantaError> {
        let id = id.to_owned();
        self.detached(async move |ctl| ctl.run_hibernation(&id).await)
            .await
    }

    pub async fn resume_session(&self, id: &str) -> Result<SessionView, VantaError> {
        let id = id.to_owned();
        self.detached(async move |ctl| ctl.run_resume(&id).await)
            .await
    }

    async fn run_hibernation(&self, id: &str) -> Result<SessionView, VantaError> {
        let _active = self.begin_activity(&self.live_session(id)?);
        let (mut fsm, session) = {
            let _transition = self.transitions.lock();
            let session = self.live_session(id)?;
            let mut fsm = running_fsm(&session)?;
            fsm.apply(FsmEvent::Hibernate)?;
            self.set_state(&session, fsm.state())?;
            (fsm, session)
        };
        if let Err(error) = self.save_for_later(&session).await {
            let _transition = self.transitions.lock();
            let current = self.session(id)?;
            if current.state == SessionState::Hibernating {
                self.set_state(&current, SessionState::Active)?;
            }
            return Err(error);
        }
        self.stop_browser(&session).await;
        let session = {
            let _transition = self.transitions.lock();
            let mut current = self.session(id)?;
            if current.state != SessionState::Hibernating {
                self.forget_hibernation(id)?;
                return Err(closed_meanwhile());
            }
            fsm.apply(FsmEvent::HibernateSynced)?;
            self.release_lease(&current)?;
            current.control_mode = fsm.control_mode();
            self.enter_state(current, &fsm)?
        };
        self.profile_versions.lock().remove(id);
        self.activity.lock().remove(id);
        self.clear_explicit_takeover(id);
        self.cut_viewers(id);
        self.view(session)
    }

    async fn save_for_later(&self, session: &SessionRecord) -> Result<(), VantaError> {
        let state = self.export_state(session).await?;
        let _transition = self.transitions.lock();
        let current = self.session(&session.id)?;
        if current.state != SessionState::Hibernating {
            return Err(closed_meanwhile());
        }
        if Self::writes_profile(session)
            && let Err(error) = self.commit_profile(&current, state.clone())
        {
            self.report_unsaved_profile(&current, &error);
        }
        let saved = Hibernated {
            state,
            profile_version: self.profile_versions.lock().get(&session.id).copied(),
        };
        let saved = serde_json::to_vec(&saved)
            .map_err(|_| VantaError::new(ErrorCode::Internal, "cannot encode the session state"))?;
        self.store
            .put_vault_secret(&vault_entry(&session.id), &saved, &self.config.vault_key)
    }

    async fn run_resume(&self, id: &str) -> Result<SessionView, VantaError> {
        let (mut fsm, session, _preparing) = self.begin_resume(id)?;
        let _active = self.begin_activity(&session);
        let outcome = match self.wake(&session).await {
            Ok(()) => self.complete_resume(&mut fsm, id),
            Err(error) => Err(error),
        };
        match outcome {
            Ok(session) => self.view(session),
            Err(error) => {
                tracing::warn!(session = id, %error, "session not resumed");
                self.stop_browser(&session).await;
                let _transition = self.transitions.lock();
                let mut current = self.session(id)?;
                if current.state == SessionState::Booting {
                    self.release_lease(&current)?;
                    current.state = SessionState::Hibernated;
                    current.updated_at_ms = now_ms();
                    self.store.upsert_session(&current)?;
                    self.activity.lock().remove(id);
                }
                Err(error)
            }
        }
    }

    fn begin_resume(&self, id: &str) -> Result<(Fsm, SessionRecord, Preparing<'_>), VantaError> {
        let _transition = self.transitions.lock();
        let mut session = self.live_session(id)?;
        if session.state != SessionState::Hibernated {
            return Err(VantaError::new(
                ErrorCode::NotReady,
                format!(
                    "session '{id}' is not hibernated: it is {:?}",
                    session.state
                ),
            ));
        }

        let mut fsm = running_fsm(&SessionRecord {
            state: SessionState::Active,
            ..session.clone()
        })?;
        for event in [
            FsmEvent::Hibernate,
            FsmEvent::HibernateSynced,
            FsmEvent::Resume,
        ] {
            fsm.apply(event)?;
        }
        session.node_id =
            self.choose_node(&session.config, self.config.local_executor.is_some())?;

        let preparing = self.prepare(id);
        if let Some(name) = session.profile_name.clone()
            && session.fencing_token != 0
        {
            session.fencing_token = self.lease_for_session(&name, &session)?;
        }
        let session = self.enter_state(session, &fsm)?;
        Ok((fsm, session, preparing))
    }

    async fn wake(&self, session: &SessionRecord) -> Result<(), VantaError> {
        let secret = self
            .store
            .get_vault_secret(&vault_entry(&session.id), &self.config.vault_key)?;

        let saved: Hibernated = serde_json::from_slice(&secret).map_err(|_| {
            VantaError::new(ErrorCode::Internal, "saved session state is unreadable")
        })?;
        self.boot_or_fail(session).await?;
        self.fill(session, &saved.state).await?;
        if let Some(version) = saved.profile_version {
            self.profile_versions
                .lock()
                .insert(session.id.clone(), version);
        }
        self.verify_page(session).await
    }

    fn complete_resume(&self, fsm: &mut Fsm, id: &str) -> Result<SessionRecord, VantaError> {
        let _transition = self.transitions.lock();
        let current = self.session(id)?;
        if current.state != SessionState::Booting {
            return Err(closed_meanwhile());
        }
        fsm.apply(FsmEvent::BootVerified)?;
        fsm.apply(FsmEvent::Attach)?;
        let session = self.enter_state(current, fsm)?;
        self.forget_hibernation(id)?;
        Ok(session)
    }

    fn enter_state(
        &self,
        mut session: SessionRecord,
        fsm: &Fsm,
    ) -> Result<SessionRecord, VantaError> {
        let before = std::mem::replace(&mut session.state, fsm.state());
        session.updated_at_ms = now_ms();
        self.store.upsert_session(&session)?;
        self.telemetry.publish(Event::lifecycle_transition(
            &session.id,
            before,
            session.state,
        ));
        Ok(session)
    }

    pub(crate) fn forget_hibernation(&self, id: &str) -> Result<(), VantaError> {
        self.store.delete_vault_secret(&vault_entry(id)).map(drop)
    }
}

fn closed_meanwhile() -> VantaError {
    VantaError::new(
        ErrorCode::NotReady,
        "the session was closed in the meantime",
    )
}
