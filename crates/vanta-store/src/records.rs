use serde::{Deserialize, Serialize};
use vanta_proto::{
    ControlMode, EngineKind, ErrorCode, NodeHealth, ProfileMode, RenderMode, SessionConfig,
    SessionState, VantaError,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: String,
    pub engine: EngineKind,
    pub render_mode: RenderMode,
    pub state: SessionState,
    pub node_id: String,
    pub profile_name: Option<String>,
    pub profile_mode: ProfileMode,
    pub fencing_token: u64,
    pub read_only: bool,
    pub control_mode: ControlMode,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub config: SessionConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeRecord {
    pub id: String,
    pub zone: String,
    pub endpoint: String,
    pub health: NodeHealth,
    pub tags: Vec<String>,
    pub engines: Vec<EngineKind>,
    pub ram_total_mb: u64,
    pub ram_used_mb: u64,
    pub active_sessions: u32,
    pub last_heartbeat_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileMeta {
    pub name: String,
    pub version: u64,
    pub fencing_token: u64,
    pub lease_holder_sid: Option<String>,
    pub lease_mode: Option<ProfileMode>,
    pub lease_expires_at_ms: Option<i64>,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecryptedProfile {
    pub meta: ProfileMeta,
    pub plaintext: Vec<u8>,
}

pub(crate) fn u64_to_i64(value: u64, field: &str) -> Result<i64, VantaError> {
    i64::try_from(value).map_err(|_| {
        VantaError::new(
            ErrorCode::InvalidArgument,
            format!("{field} value {value} exceeds sqlite signed 64-bit integer range"),
        )
    })
}

pub(crate) fn i64_to_u64(value: i64, field: &str) -> Result<u64, VantaError> {
    u64::try_from(value).map_err(|_| {
        VantaError::new(
            ErrorCode::Internal,
            format!("negative {field} value {value} stored in database"),
        )
    })
}

pub(crate) fn i64_to_u32(value: i64, field: &str) -> Result<u32, VantaError> {
    u32::try_from(value).map_err(|_| {
        VantaError::new(
            ErrorCode::Internal,
            format!("out-of-range {field} value {value} stored in database"),
        )
    })
}

pub(crate) fn engine_to_str(engine: EngineKind) -> &'static str {
    engine.as_str()
}

pub(crate) fn engine_from_str(s: &str) -> Result<EngineKind, VantaError> {
    EngineKind::parse(s).ok_or_else(|| {
        VantaError::new(
            ErrorCode::Internal,
            format!("unknown engine '{s}' stored in database"),
        )
    })
}

pub(crate) fn render_mode_to_str(mode: RenderMode) -> &'static str {
    match mode {
        RenderMode::Headless => "headless",
        RenderMode::Headful => "headful",
    }
}

pub(crate) fn render_mode_from_str(s: &str) -> Result<RenderMode, VantaError> {
    match s {
        "headless" => Ok(RenderMode::Headless),
        "headful" => Ok(RenderMode::Headful),
        _ => Err(VantaError::new(
            ErrorCode::Internal,
            format!("unknown render_mode '{s}' stored in database"),
        )),
    }
}

pub(crate) fn session_state_to_str(state: SessionState) -> &'static str {
    match state {
        SessionState::WarmIdle => "warm-idle",
        SessionState::Allocating => "allocating",
        SessionState::Booting => "booting",
        SessionState::Ready => "ready",
        SessionState::Active => "active",
        SessionState::Escalating => "escalating",
        SessionState::Hibernating => "hibernating",
        SessionState::Hibernated => "hibernated",
        SessionState::Draining => "draining",
        SessionState::Closed => "closed",
        SessionState::Failed => "failed",
    }
}

pub(crate) fn session_state_from_str(s: &str) -> Result<SessionState, VantaError> {
    match s {
        "warm-idle" => Ok(SessionState::WarmIdle),
        "allocating" => Ok(SessionState::Allocating),
        "booting" => Ok(SessionState::Booting),
        "ready" => Ok(SessionState::Ready),
        "active" => Ok(SessionState::Active),
        "escalating" => Ok(SessionState::Escalating),
        "hibernating" => Ok(SessionState::Hibernating),
        "hibernated" => Ok(SessionState::Hibernated),
        "draining" => Ok(SessionState::Draining),
        "closed" => Ok(SessionState::Closed),
        "failed" => Ok(SessionState::Failed),
        _ => Err(VantaError::new(
            ErrorCode::Internal,
            format!("unknown session state '{s}' stored in database"),
        )),
    }
}

pub(crate) fn profile_mode_to_str(mode: ProfileMode) -> &'static str {
    match mode {
        ProfileMode::ReadWrite => "read-write",
        ProfileMode::ReadOnly => "read-only",
        ProfileMode::Fork => "fork",
    }
}

pub(crate) fn profile_mode_from_str(s: &str) -> Result<ProfileMode, VantaError> {
    match s {
        "read-write" => Ok(ProfileMode::ReadWrite),
        "read-only" => Ok(ProfileMode::ReadOnly),
        "fork" => Ok(ProfileMode::Fork),
        _ => Err(VantaError::new(
            ErrorCode::Internal,
            format!("unknown profile_mode '{s}' stored in database"),
        )),
    }
}

pub(crate) fn control_mode_to_str(mode: ControlMode) -> &'static str {
    match mode {
        ControlMode::AgentActive => "agent-active",
        ControlMode::HumanControl => "human-control",
        ControlMode::ReadOnlyLocked => "read-only-locked",
    }
}

pub(crate) fn control_mode_from_str(s: &str) -> Result<ControlMode, VantaError> {
    match s {
        "agent-active" => Ok(ControlMode::AgentActive),
        "human-control" => Ok(ControlMode::HumanControl),
        "read-only-locked" => Ok(ControlMode::ReadOnlyLocked),
        _ => Err(VantaError::new(
            ErrorCode::Internal,
            format!("unknown control_mode '{s}' stored in database"),
        )),
    }
}

pub(crate) fn node_health_to_str(health: NodeHealth) -> &'static str {
    match health {
        NodeHealth::Healthy => "healthy",
        NodeHealth::Degraded => "degraded",
        NodeHealth::Draining => "draining",
        NodeHealth::Offline => "offline",
    }
}

pub(crate) fn node_health_from_str(s: &str) -> Result<NodeHealth, VantaError> {
    match s {
        "healthy" => Ok(NodeHealth::Healthy),
        "degraded" => Ok(NodeHealth::Degraded),
        "draining" => Ok(NodeHealth::Draining),
        "offline" => Ok(NodeHealth::Offline),
        _ => Err(VantaError::new(
            ErrorCode::Internal,
            format!("unknown node health '{s}' stored in database"),
        )),
    }
}
