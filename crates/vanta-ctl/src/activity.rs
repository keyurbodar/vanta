use crate::ControlPlane;
use crate::control::now_ms;
use crate::sessions::is_live;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::time::MissedTickBehavior;
use vanta_proto::{ErrorCode, SessionState, VantaError};
use vanta_store::{HbStore, SessionRecord};

const REAP_INTERVAL: Duration = Duration::from_millis(500);

const ROUNDS_PER_RENEWAL: u32 = 10;

const RECENT_USE_MS: i64 = 15_000;
const MIN_LEASE_TTL_SECS: u64 = 60;

pub(crate) struct Activity {
    last_activity_ms: i64,
    idle_timeout_ms: i64,
    running: u32,
}

impl Activity {
    fn since(session: &SessionRecord, last_activity_ms: i64) -> Self {
        Self {
            last_activity_ms,
            idle_timeout_ms: secs_to_ms(session.config.idle_timeout_secs.max(1)),
            running: 0,
        }
    }
}

pub(crate) struct ActiveSession<'a> {
    ctl: &'a ControlPlane,
    session_id: String,
}

impl Drop for ActiveSession<'_> {
    fn drop(&mut self) {
        if let Some(activity) = self.ctl.activity.lock().get_mut(&self.session_id) {
            activity.running = activity.running.saturating_sub(1);
            activity.last_activity_ms = now_ms();
        }
    }
}

fn secs_to_ms(secs: u64) -> i64 {
    i64::try_from(secs.saturating_mul(1000)).unwrap_or(i64::MAX)
}

pub(crate) fn lease_ttl_ms(session: &SessionRecord) -> i64 {
    let idle = session.config.idle_timeout_secs;
    secs_to_ms(idle.saturating_mul(2).max(MIN_LEASE_TTL_SECS))
}

pub(crate) fn recover_activity(store: &HbStore) -> Result<HashMap<String, Activity>, VantaError> {
    Ok(store
        .list_sessions()?
        .into_iter()
        .filter(|session| is_live(session.state) && session.state != SessionState::Hibernated)
        .map(|session| {
            let activity = Activity::since(&session, session.updated_at_ms);
            (session.id, activity)
        })
        .collect())
}

pub(crate) fn spawn_idle_reaper(ctl: &Arc<ControlPlane>) {
    let Ok(runtime) = Handle::try_current() else {
        tracing::warn!("no async runtime: idle sessions will not be closed");
        return;
    };
    let ctl = Arc::downgrade(ctl);
    runtime.spawn(async move {
        let mut ticks = tokio::time::interval(REAP_INTERVAL);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut round = 0u32;
        loop {
            ticks.tick().await;
            let Some(ctl) = ctl.upgrade() else { return };
            round = round.wrapping_add(1);
            if round.is_multiple_of(ROUNDS_PER_RENEWAL) {
                ctl.renew_leases_in_use();
            }
            for id in ctl.idle_sessions() {
                let ctl = ctl.clone();

                tokio::spawn(async move { ctl.close_idle(&id).await });
            }
        }
    });
}

impl ControlPlane {
    pub(crate) fn begin_activity(&self, session: &SessionRecord) -> ActiveSession<'_> {
        {
            let mut activity = self.activity.lock();
            let entry = activity
                .entry(session.id.clone())
                .or_insert_with(|| Activity::since(session, now_ms()));
            entry.running = entry.running.saturating_add(1);
            entry.last_activity_ms = now_ms();
        }
        self.keep_lease(&session.id);
        ActiveSession {
            ctl: self,
            session_id: session.id.clone(),
        }
    }

    pub(crate) fn touch(&self, id: &str) {
        if let Some(activity) = self.activity.lock().get_mut(id) {
            activity.last_activity_ms = now_ms();
        }
    }

    fn keep_lease(&self, id: &str) {
        let _transition = self.transitions.lock();
        if let Err(error) = self.renew_lease(id) {
            tracing::warn!(session = id, %error, "profile lease not renewed");
        }
    }

    pub(crate) fn renew_lease(&self, id: &str) -> Result<(), VantaError> {
        let mut session = self.session(id)?;
        let Some(name) = session.profile_name.clone() else {
            return Ok(());
        };

        if session.fencing_token == 0
            || !is_live(session.state)
            || session.state == SessionState::Hibernated
        {
            return Ok(());
        }
        let profile = self.profile(&name)?;
        if profile.lease_holder_sid.as_deref() != Some(id) {
            return Err(VantaError::new(
                ErrorCode::LeaseConflict,
                format!("session '{id}' lost its lease on profile '{name}'"),
            ));
        }
        let left = profile
            .lease_expires_at_ms
            .map_or(0, |expires| expires.saturating_sub(now_ms()));
        if left >= lease_ttl_ms(&session) / 4 * 3 {
            return Ok(());
        }
        session.fencing_token = self.lease_for_session(&name, &session)?;
        self.store.upsert_session(&session)
    }

    fn renew_leases_in_use(&self) {
        let in_use: Vec<String> = {
            let activity = self.activity.lock();
            let now = now_ms();
            let in_use = activity.iter().filter(|(_, activity)| {
                activity.running > 0
                    || now.saturating_sub(activity.last_activity_ms) < RECENT_USE_MS
            });
            in_use.map(|(id, _)| id.clone()).collect()
        };
        for id in in_use {
            self.keep_lease(&id);
        }
    }

    fn idle_sessions(&self) -> Vec<String> {
        let now = now_ms();
        let activity = self.activity.lock();
        activity
            .iter()
            .filter(|(_, activity)| {
                activity.running == 0
                    && now.saturating_sub(activity.last_activity_ms) >= activity.idle_timeout_ms
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    async fn close_idle(&self, id: &str) {
        let session = match self.session(id) {
            Ok(session) => session,
            Err(error) => {
                tracing::warn!(session = id, %error, "idle session is unreadable");
                return;
            }
        };
        if !is_live(session.state) || session.state == SessionState::Hibernated {
            let mut activity = self.activity.lock();

            if activity.get(id).is_some_and(|entry| entry.running == 0) {
                activity.remove(id);
            }
            return;
        }
        tracing::info!(session = id, "closing idle session");
        if let Err(error) = self.close_session(id).await {
            tracing::warn!(session = id, %error, "idle session not closed");
        }
    }
}
