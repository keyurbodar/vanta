use crate::ControlPlane;
use crate::control::{now_ms, validate_name};
use crate::error::{invalid, not_found};
use crate::portable::ProfileWriter;
use crate::sessions::is_live;
use serde::Deserialize;
use vanta_flow_core::{FLOW_SPEC_VERSION, FlowSpec, is_credential_header};
use vanta_proto::{ErrorCode, VantaError};
use vanta_store::ProfileMeta;

const DEFAULT_LEASE_TTL_MS: i64 = 60_000;
const MAX_LEASE_TTL_MS: i64 = 24 * 60 * 60 * 1000;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LeaseRequest {
    #[serde(alias = "sid", alias = "holder")]
    session_id: String,
    ttl_ms: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PutProfileRequest {
    #[serde(alias = "sid")]
    session_id: String,
    fencing_token: u64,

    base_version: Option<u64>,
    payload_base64: String,
}

impl ControlPlane {
    pub(crate) fn ensure_profile(&self, name: &str) -> Result<(), VantaError> {
        validate_name("profile name", name)?;
        if self.store.get_profile_meta(name)?.is_none() {
            self.store
                .put_profile_encrypted(name, &[], &self.config.vault_key)?;
        }
        Ok(())
    }

    pub(crate) fn profile(&self, name: &str) -> Result<ProfileMeta, VantaError> {
        self.store
            .get_profile_meta(name)?
            .ok_or_else(|| not_found("profile", name))
    }

    pub(crate) fn lease_profile(
        &self,
        name: &str,
        request: &LeaseRequest,
    ) -> Result<ProfileMeta, VantaError> {
        validate_name("lease holder", &request.session_id)?;
        let ttl_ms = request.ttl_ms.unwrap_or(DEFAULT_LEASE_TTL_MS);
        if !(1..=MAX_LEASE_TTL_MS).contains(&ttl_ms) {
            return Err(invalid("ttl_ms must be between 1 ms and 24 hours"));
        }
        let _transition = self.transitions.lock();
        let holder = self.store.get_session(&request.session_id)?;
        if holder.is_some_and(|session| is_live(session.state)) {
            return Err(VantaError::new(
                ErrorCode::LeaseConflict,
                "a session's profile lease is managed with the session",
            ));
        }
        self.ensure_profile(name)?;
        self.store
            .acquire_profile_rw_lease(name, &request.session_id, now_ms(), ttl_ms)?;
        self.profile(name)
    }

    pub(crate) fn put_profile_fenced(
        &self,
        name: &str,
        request: &PutProfileRequest,
    ) -> Result<ProfileMeta, VantaError> {
        validate_name("profile name", name)?;
        validate_name("session id", &request.session_id)?;
        let plaintext = decode_base64(&request.payload_base64)?;
        let writer = ProfileWriter {
            session_id: &request.session_id,
            fencing_token: request.fencing_token,
            base_version: request.base_version,
        };
        let _transition = self.transitions.lock();
        self.write_profile(name, &writer, &plaintext)
    }

    pub(crate) fn delete_profile(&self, name: &str) -> Result<(), VantaError> {
        let _transition = self.transitions.lock();
        let profile = self.profile(name)?;
        let leased = profile
            .lease_expires_at_ms
            .is_some_and(|expires| expires > now_ms());
        if let (true, Some(holder)) = (leased, profile.lease_holder_sid) {
            return Err(VantaError::with_detail(
                ErrorCode::LeaseConflict,
                format!("profile '{name}' is in use by '{holder}'"),
                holder,
            ));
        }
        self.store.delete_profile(name)?;
        Ok(())
    }

    pub(crate) fn save_flow(&self, flow: &FlowSpec) -> Result<(), VantaError> {
        validate_name("flow name", &flow.name)?;
        if flow.version != FLOW_SPEC_VERSION {
            return Err(invalid(format!(
                "flow version must be {FLOW_SPEC_VERSION}, got {}",
                flow.version
            )));
        }
        if flow.steps.is_empty() {
            return Err(invalid("a flow needs at least one step"));
        }
        let mut headers = flow.steps.iter().flat_map(|step| &step.headers);
        if let Some(header) =
            headers.find(|h| is_credential_header(&h.name) && !h.value.contains("{{"))
        {
            return Err(invalid(format!(
                "header '{}' holds a literal credential: use a {{{{param}}}} instead",
                header.name
            )));
        }
        self.store.save_flow(flow)
    }

    pub(crate) fn flow(&self, name: &str) -> Result<FlowSpec, VantaError> {
        self.store
            .get_flow(name)?
            .ok_or_else(|| not_found("flow", name))
    }

    pub(crate) fn delete_flow(&self, name: &str) -> Result<(), VantaError> {
        if self.store.delete_flow(name)? {
            Ok(())
        } else {
            Err(not_found("flow", name))
        }
    }
}

fn decode_base64(input: &str) -> Result<Vec<u8>, VantaError> {
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if !bytes.len().is_multiple_of(4) {
        return Err(invalid("payload_base64 length must be a multiple of 4"));
    }

    let val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };

    let (chunks, remainder) = bytes.as_chunks::<4>();
    if !remainder.is_empty() {
        return Err(invalid("payload_base64 length must be a multiple of 4"));
    }

    let mut out = Vec::with_capacity(chunks.len() * 3);
    let last_idx = chunks.len() - 1;

    for (idx, chunk) in chunks.iter().enumerate() {
        let is_last = idx == last_idx;
        let a = val(chunk[0]).ok_or_else(|| invalid("invalid base64 character"))?;
        let b = val(chunk[1]).ok_or_else(|| invalid("invalid base64 character"))?;

        match (chunk[2], chunk[3]) {
            (b'=', b'=') if is_last => {
                if (b & 0x0f) != 0 {
                    return Err(invalid("non-canonical base64 padding"));
                }
                out.push((a << 2) | (b >> 4));
            }
            (c_byte, b'=') if is_last => {
                let c = val(c_byte).ok_or_else(|| invalid("invalid base64 character"))?;
                if (c & 0x03) != 0 {
                    return Err(invalid("non-canonical base64 padding"));
                }
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (c >> 2));
            }
            (c_byte, d_byte) => {
                let c = val(c_byte).ok_or_else(|| invalid("invalid base64 character"))?;
                let d = val(d_byte).ok_or_else(|| invalid("invalid base64 character"))?;
                out.push((a << 2) | (b >> 4));
                out.push((b << 4) | (c >> 2));
                out.push((c << 6) | d);
            }
        }
    }

    Ok(out)
}
