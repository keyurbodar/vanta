use crate::ControlPlane;
use crate::auth::origin_of;
use crate::error::not_found;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use vanta_proto::{
    CommandRequest, ErrorCode, PortableSessionState, ProfileMode, SessionState, StorageEntry,
    VantaError,
};
use vanta_store::{ProfileMeta, SessionRecord};
use vanta_telemetry::{Category, Event};

const STATE_TIMEOUT: Duration = Duration::from_secs(30);

const ORIGIN_TIMEOUT: Duration = Duration::from_secs(10);
const ALL_ORIGINS_TIMEOUT: Duration = Duration::from_secs(60);

const BLANK: &str = "about:blank";

pub(crate) struct ProfileWriter<'a> {
    pub(crate) session_id: &'a str,
    pub(crate) fencing_token: u64,

    pub(crate) base_version: Option<u64>,
}

impl ControlPlane {
    async fn ask_browser(
        &self,
        session: &SessionRecord,
        command: &str,
        args: Value,
        timeout: Duration,
    ) -> Result<Value, VantaError> {
        let request = CommandRequest {
            session_id: Some(session.id.clone()),
            command: command.to_owned(),
            args_json: args.to_string(),
            timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
        };
        let response = self.run_on_node(session, request).await?;
        if let Some(error) = response.error {
            return Err(error);
        }
        serde_json::from_str(&response.data_json).map_err(|_| {
            VantaError::new(ErrorCode::TransportFailed, "node sent an unreadable result")
        })
    }

    pub(crate) async fn export_state(
        &self,
        session: &SessionRecord,
    ) -> Result<PortableSessionState, VantaError> {
        let mut saved = self
            .ask_browser(session, "state", json!({ "action": "save" }), STATE_TIMEOUT)
            .await?;

        let state = saved.get_mut("state").map(Value::take).unwrap_or_default();

        serde_json::from_value(state).map_err(|_| {
            VantaError::new(
                ErrorCode::TransportFailed,
                "node sent an unreadable session state",
            )
        })
    }

    pub(crate) async fn import_state(
        &self,
        session: &SessionRecord,
        state: &PortableSessionState,
    ) -> Result<(), VantaError> {
        self.import_within(session, state, STATE_TIMEOUT).await
    }

    async fn import_within(
        &self,
        session: &SessionRecord,
        state: &PortableSessionState,
        timeout: Duration,
    ) -> Result<(), VantaError> {
        let args = json!({ "action": "load", "state": state });
        self.ask_browser(session, "state", args, timeout)
            .await
            .map(drop)
    }

    pub(crate) async fn open_blank(&self, session: &SessionRecord) -> Result<(), VantaError> {
        self.ask_browser(session, "open", json!({ "url": BLANK }), STATE_TIMEOUT)
            .await
            .map(drop)
    }

    pub(crate) async fn boot_or_fail(&self, session: &SessionRecord) -> Result<(), VantaError> {
        match self.boot(session).await? {
            Some(true) => Ok(()),
            Some(false) => self.open_blank(session).await,
            None => Err(VantaError::new(
                ErrorCode::NotReady,
                format!("node '{}' cannot be reached", session.node_id),
            )),
        }
    }

    pub(crate) async fn fill(
        &self,
        session: &SessionRecord,
        state: &PortableSessionState,
    ) -> Result<(), VantaError> {
        if let Some(saved) = self.load_profile(session)? {
            let here = origin_of(&state.url);
            let mut elsewhere = saved.local_storage;
            elsewhere.retain(|entry| entry.origin != here);
            self.seed_storage(session, elsewhere).await;
        }
        self.import_state(session, state).await
    }

    pub(crate) async fn verify_page(&self, session: &SessionRecord) -> Result<(), VantaError> {
        self.ask_browser(session, "get", json!({ "kind": "url" }), STATE_TIMEOUT)
            .await
            .map(drop)
    }

    pub(crate) fn load_profile(
        &self,
        session: &SessionRecord,
    ) -> Result<Option<PortableSessionState>, VantaError> {
        let Some(name) = &session.profile_name else {
            return Ok(None);
        };
        let profile = self
            .store
            .get_profile_decrypted(name, &self.config.vault_key)?
            .ok_or_else(|| not_found("profile", name))?;
        self.profile_versions
            .lock()
            .insert(session.id.clone(), profile.meta.version);
        if profile.plaintext.is_empty() {
            return Ok(None);
        }
        let state = serde_json::from_slice(&profile.plaintext).ok();
        if state.is_none() {
            tracing::warn!(
                profile = name,
                "profile holds no browser state: left as it is"
            );
        }
        Ok(state)
    }

    pub(crate) async fn hydrate_profile(
        &self,
        session: &SessionRecord,
        browser_is_up: bool,
    ) -> Result<bool, VantaError> {
        let Some(saved) = self.load_profile(session)? else {
            return Ok(false);
        };
        if !browser_is_up {
            self.open_blank(session).await?;
        }
        let cookies = PortableSessionState {
            local_storage: Vec::new(),
            ..blank_state(session, saved.cookies)
        };
        self.import_state(session, &cookies).await?;
        self.seed_storage(session, saved.local_storage).await;
        Ok(true)
    }

    pub(crate) async fn seed_storage(&self, session: &SessionRecord, entries: Vec<StorageEntry>) {
        let mut sites: Vec<Vec<StorageEntry>> = Vec::new();
        for entry in entries {
            match sites.iter_mut().find(|site| site[0].origin == entry.origin) {
                Some(site) => site.push(entry),
                None => sites.push(vec![entry]),
            }
        }
        let started = Instant::now();
        for site in sites {
            let origin = site[0].origin.clone();
            let left = ALL_ORIGINS_TIMEOUT.saturating_sub(started.elapsed());
            if left.is_zero() {
                tracing::warn!(
                    session = session.id,
                    "too many sites: storage only partly loaded"
                );
                return;
            }
            let state = PortableSessionState {
                local_storage: site,
                ..blank_state(session, Vec::new())
            };
            let timeout = left.min(ORIGIN_TIMEOUT);
            if let Err(error) = self.import_within(session, &state, timeout).await {
                tracing::warn!(session = session.id, origin, %error, "storage not loaded");
            }
        }
    }

    pub(crate) fn writes_profile(session: &SessionRecord) -> bool {
        session.profile_name.is_some()
            && session.profile_mode == ProfileMode::ReadWrite
            && matches!(
                session.state,
                SessionState::Ready | SessionState::Active | SessionState::Escalating
            )
    }

    pub(crate) fn commit_profile(
        &self,
        session: &SessionRecord,
        live: PortableSessionState,
    ) -> Result<(), VantaError> {
        let Some(name) = &session.profile_name else {
            return Ok(());
        };
        let current = self
            .store
            .get_profile_decrypted(name, &self.config.vault_key)?
            .ok_or_else(|| not_found("profile", name))?;
        let saved = if current.plaintext.is_empty() {
            None
        } else {
            let saved = serde_json::from_slice(&current.plaintext).map_err(|_| {
                VantaError::new(
                    ErrorCode::InvalidArgument,
                    format!("profile '{name}' holds something other than browser state"),
                )
            })?;
            Some(saved)
        };
        let merged = merge_profile(saved, live);
        let plaintext = serde_json::to_vec(&merged)
            .map_err(|_| VantaError::new(ErrorCode::Internal, "cannot encode the profile"))?;
        let writer = ProfileWriter {
            session_id: &session.id,
            fencing_token: session.fencing_token,

            base_version: self.profile_versions.lock().get(&session.id).copied(),
        };
        let written = self.write_profile(name, &writer, &plaintext)?;
        self.profile_versions
            .lock()
            .insert(session.id.clone(), written.version);
        Ok(())
    }

    pub(crate) fn write_profile(
        &self,
        name: &str,
        writer: &ProfileWriter<'_>,
        plaintext: &[u8],
    ) -> Result<ProfileMeta, VantaError> {
        if let (Some(base), Some(current)) =
            (writer.base_version, self.store.get_profile_meta(name)?)
            && current.version != base
        {
            return Err(VantaError::new(
                ErrorCode::LeaseConflict,
                format!(
                    "stale profile delta: '{name}' is at version {}, not {base}",
                    current.version
                ),
            ));
        }
        self.store.put_profile_encrypted_fenced(
            name,
            writer.session_id,
            writer.fencing_token,
            plaintext,
            &self.config.vault_key,
        )
    }

    pub(crate) fn report_unsaved_profile(&self, session: &SessionRecord, error: &VantaError) {
        tracing::warn!(session = session.id, profile = session.profile_name, %error, "profile not saved");
        self.telemetry.publish(
            Event::new(
                Category::System,
                "profile.commit_failed",
                json!({ "profile": session.profile_name, "code": error.code }),
            )
            .with_session(&session.id),
        );
    }
}

fn blank_state(
    session: &SessionRecord,
    cookies: Vec<vanta_proto::CookieEntry>,
) -> PortableSessionState {
    PortableSessionState {
        url: BLANK.to_owned(),
        scroll_x: 0.0,
        scroll_y: 0.0,
        viewport: session.config.viewport,
        cookies,
        local_storage: Vec::new(),
        session_storage: Vec::new(),
    }
}

fn merge_profile(
    saved: Option<PortableSessionState>,
    live: PortableSessionState,
) -> PortableSessionState {
    let here = match live.local_storage.first() {
        Some(entry) => entry.origin.clone(),
        None => origin_of(&live.url).to_owned(),
    };
    let elsewhere = saved
        .into_iter()
        .flat_map(|saved| saved.local_storage)
        .filter(|entry| entry.origin != here);
    PortableSessionState {
        url: BLANK.to_owned(),
        scroll_x: 0.0,
        scroll_y: 0.0,
        local_storage: elsewhere.chain(live.local_storage).collect(),
        session_storage: Vec::new(),
        ..live
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vanta_proto::Viewport;

    fn state(url: &str, storage: &[(&str, &str)]) -> PortableSessionState {
        PortableSessionState {
            url: url.to_owned(),
            scroll_x: 3.0,
            scroll_y: 4.0,
            viewport: Viewport::default(),
            cookies: Vec::new(),
            local_storage: storage
                .iter()
                .map(|(origin, value)| StorageEntry {
                    origin: (*origin).to_owned(),
                    key: "k".to_owned(),
                    value: (*value).to_owned(),
                })
                .collect(),
            session_storage: Vec::new(),
        }
    }

    #[test]
    fn only_the_visited_site_is_replaced() {
        let saved = || {
            Some(state(
                BLANK,
                &[("https://a.com", "1"), ("https://b.com", "2")],
            ))
        };
        let merged = merge_profile(saved(), state("https://a.com/x", &[("https://a.com", "9")]));
        let expected = state(BLANK, &[("https://b.com", "2"), ("https://a.com", "9")]);
        assert_eq!(merged.local_storage, expected.local_storage);
        assert_eq!((merged.url.as_str(), merged.scroll_y), (BLANK, 0.0));

        let merged = merge_profile(saved(), state("https://a.com/x?y", &[]));
        assert_eq!(merged.local_storage, expected.local_storage[..1]);

        let merged = merge_profile(saved(), state(BLANK, &[]));
        assert_eq!(merged.local_storage.len(), 2);
    }
}
