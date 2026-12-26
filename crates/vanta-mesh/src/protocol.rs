use crate::frame::{FrameError, MAX_MESH_FRAME_BYTES};
use bytes::{Bytes, BytesMut};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use vanta_proto::{
    CommandRequest, CommandResponse, ErrorCode, NodeHealth, NodeInfo, SessionConfig, VantaError,
};
use vanta_vault::{MIN_BLOB_LEN, VAULT_WIRE_VERSION, VaultKey, decrypt_blob, encrypt_blob};

pub const MAX_PROFILE_DELTA_BLOB_BYTES: usize = MAX_MESH_FRAME_BYTES - 64 * 1024;

const MAX_PROFILE_ID_BYTES: usize = 256;
const DELTA_AAD_DOMAIN: &[u8] = b"vanta-mesh/profile-delta/1\0";

#[derive(Debug, Clone, PartialEq)]
pub enum MeshRequest {
    ExecCommand(CommandRequest),
    RegisterNode(NodeInfo),
    Heartbeat(NodeHeartbeat),
    PushProfileDelta(ProfileDeltaChunk),
    PullProfileDelta(ProfileDeltaPull),
    CreateSession(CreateSessionMeshRequest),
    CloseSession(CloseSessionMeshRequest),
}

impl MeshRequest {
    pub fn needs_control_plane(&self) -> bool {
        match self {
            Self::ExecCommand(_) | Self::CreateSession(_) | Self::CloseSession(_) => true,
            Self::RegisterNode(_)
            | Self::Heartbeat(_)
            | Self::PushProfileDelta(_)
            | Self::PullProfileDelta(_) => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeshResponse {
    ExecCommand(CommandResponse),
    RegisterNode(NodeRegistered),
    Heartbeat(HeartbeatAck),
    PushProfileDelta(ProfileDeltaAck),
    PullProfileDelta(ProfileDeltaChunk),
    SessionCreated { session_id: String, ready: bool },
    SessionClosed { session_id: String },
    Error(VantaError),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreateSessionMeshRequest {
    pub session_id: String,
    pub config: SessionConfig,

    pub fencing_token: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloseSessionMeshRequest {
    pub session_id: String,
    pub fencing_token: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeshLiveViewFrame {
    Open(MeshLiveViewOpen),

    Opened,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeshLiveViewOpen {
    pub session_id: String,
    pub http_port: u16,

    pub http_ip: Option<IpAddr>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeshDatagram {
    Screencast(ScreencastFragment),
    Heartbeat(NodeHeartbeat),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeHeartbeat {
    pub node_id: String,
    pub seq: u64,
    pub sent_at_ms: i64,
    pub health: NodeHealth,
    pub free_ram_mb: u64,
    pub active_sessions: u32,
    pub warm_chrome_slots: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeRegistered {
    pub node_id: String,
    pub heartbeat_interval_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeartbeatAck {
    pub seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileDeltaAck {
    pub profile_id: String,
    pub version: u64,
    pub chunk_index: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileDeltaPull {
    pub profile_id: String,
    pub since_version: u64,
    pub chunk_index: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileDeltaMeta {
    pub profile_id: String,
    pub base_version: u64,
    pub version: u64,

    pub fencing_token: u64,
    pub chunk_index: u32,
    pub chunk_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileDeltaChunk {
    pub meta: ProfileDeltaMeta,
    pub blob: Bytes,
}

impl ProfileDeltaMeta {
    fn validate(&self) -> Result<(), FrameError> {
        if self.profile_id.is_empty() || self.profile_id.len() > MAX_PROFILE_ID_BYTES {
            return Err(FrameError::Malformed("profile id length out of range"));
        }
        if self.chunk_index >= self.chunk_count {
            return Err(FrameError::Malformed("chunk index out of range"));
        }
        if self.version <= self.base_version {
            return Err(FrameError::Malformed("delta does not advance version"));
        }
        Ok(())
    }

    fn aad(&self) -> Vec<u8> {
        let mut aad = Vec::with_capacity(DELTA_AAD_DOMAIN.len() + 32 + self.profile_id.len());
        aad.extend_from_slice(DELTA_AAD_DOMAIN);
        aad.extend_from_slice(&self.base_version.to_be_bytes());
        aad.extend_from_slice(&self.version.to_be_bytes());
        aad.extend_from_slice(&self.fencing_token.to_be_bytes());
        aad.extend_from_slice(&self.chunk_index.to_be_bytes());
        aad.extend_from_slice(&self.chunk_count.to_be_bytes());
        aad.extend_from_slice(self.profile_id.as_bytes());
        aad
    }
}

impl ProfileDeltaChunk {
    pub fn seal(
        key: &VaultKey,
        meta: ProfileDeltaMeta,
        plaintext: &[u8],
    ) -> Result<Self, VantaError> {
        meta.validate()?;
        if plaintext.len() > MAX_PROFILE_DELTA_BLOB_BYTES - MIN_BLOB_LEN {
            return Err(VantaError::new(
                ErrorCode::LimitExceeded,
                "profile delta chunk too large",
            ));
        }
        let blob = encrypt_blob(key, plaintext, &meta.aad())?.into();
        Ok(Self { meta, blob })
    }

    pub fn open(&self, key: &VaultKey) -> Result<Vec<u8>, VantaError> {
        decrypt_blob(key, &self.blob, &self.meta.aad())
    }

    pub(crate) fn validate(&self) -> Result<(), FrameError> {
        self.meta.validate()?;
        if self.blob.len() > MAX_PROFILE_DELTA_BLOB_BYTES {
            return Err(FrameError::Oversized(self.blob.len()));
        }
        if self.blob.len() < MIN_BLOB_LEN || self.blob.first() != Some(&VAULT_WIRE_VERSION) {
            return Err(FrameError::Malformed("delta is not a vault blob"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreencastFrame {
    pub session_id: String,
    pub seq: u64,
    pub timestamp_ms: u64,
    pub keyframe: bool,
    pub data: Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreencastFragment {
    pub session_id: String,
    pub seq: u64,
    pub timestamp_ms: u64,
    pub keyframe: bool,
    pub index: u16,
    pub count: u16,
    pub data: Bytes,
}

impl ScreencastFrame {
    pub fn fragment(&self, max_datagram_size: usize) -> Result<Vec<MeshDatagram>, VantaError> {
        if self.session_id.is_empty() || self.session_id.len() > usize::from(u8::MAX) {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "session id must be 1..=255 bytes",
            ));
        }
        if self.data.is_empty() || self.data.len() > MAX_MESH_FRAME_BYTES {
            return Err(VantaError::new(
                ErrorCode::LimitExceeded,
                "screencast frame size out of range",
            ));
        }
        let room = max_datagram_size
            .checked_sub(ScreencastFragment::encoded_overhead(&self.session_id))
            .filter(|room| *room > 0)
            .ok_or_else(|| VantaError::new(ErrorCode::LimitExceeded, "datagram size too small"))?;
        let count = u16::try_from(self.data.len().div_ceil(room))
            .map_err(|_| VantaError::new(ErrorCode::LimitExceeded, "too many frame fragments"))?;
        Ok((0..count)
            .map(|index| {
                let start = usize::from(index) * room;
                let end = (start + room).min(self.data.len());
                MeshDatagram::Screencast(ScreencastFragment {
                    session_id: self.session_id.clone(),
                    seq: self.seq,
                    timestamp_ms: self.timestamp_ms,
                    keyframe: self.keyframe,
                    index,
                    count,
                    data: self.data.slice(start..end),
                })
            })
            .collect())
    }
}

#[derive(Debug)]
pub struct ScreencastReassembler {
    session_id: String,
    partial: Option<PartialFrame>,
    last_completed: Option<u64>,
}

#[derive(Debug)]
struct PartialFrame {
    seq: u64,
    parts: Vec<Option<Bytes>>,
    received: usize,
    bytes: usize,
}

impl ScreencastReassembler {
    pub fn new(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            partial: None,
            last_completed: None,
        }
    }

    pub fn push(&mut self, fragment: ScreencastFragment) -> Option<ScreencastFrame> {
        if fragment.session_id != self.session_id
            || self.last_completed.is_some_and(|done| fragment.seq <= done)
            || self.partial.as_ref().is_some_and(|p| fragment.seq < p.seq)
        {
            return None;
        }
        let count = usize::from(fragment.count);
        let mut partial = self
            .partial
            .take()
            .filter(|p| p.seq == fragment.seq)
            .unwrap_or_else(|| PartialFrame {
                seq: fragment.seq,
                parts: vec![None; count],
                received: 0,
                bytes: 0,
            });
        if partial.parts.len() == count
            && partial.bytes + fragment.data.len() <= MAX_MESH_FRAME_BYTES
            && let Some(slot @ None) = partial.parts.get_mut(usize::from(fragment.index))
        {
            partial.received += 1;
            partial.bytes += fragment.data.len();
            *slot = Some(fragment.data);
        }
        if partial.received == 0 || partial.received < partial.parts.len() {
            self.partial = Some(partial);
            return None;
        }
        self.last_completed = Some(fragment.seq);
        let mut data = BytesMut::with_capacity(partial.bytes);
        for part in partial.parts.into_iter().flatten() {
            data.extend_from_slice(&part);
        }
        Some(ScreencastFrame {
            session_id: fragment.session_id,
            seq: fragment.seq,
            timestamp_ms: fragment.timestamp_ms,
            keyframe: fragment.keyframe,
            data: data.freeze(),
        })
    }
}
