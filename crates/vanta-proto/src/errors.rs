use crate::types::EngineKind;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidArgument,
    NotFound,
    AlreadyExists,
    UnsupportedByEngine,
    ReadOnlyViolation,
    HumanTakeoverActive,
    PolicyDenied,
    SsrfBlocked,
    Timeout,
    NotReady,
    TargetCrashed,
    TransportFailed,
    LeaseConflict,
    AuthFailed,
    LimitExceeded,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Error)]
#[error("{code:?}: {message}")]
pub struct VantaError {
    pub code: ErrorCode,
    pub message: String,
    pub detail: Option<String>,
}

impl VantaError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            detail: None,
        }
    }

    pub fn with_detail(
        code: ErrorCode,
        message: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            code,
            message: message.into(),
            detail: Some(detail.into()),
        }
    }

    pub fn unsupported(engine: EngineKind, capability: &str) -> Self {
        Self {
            code: ErrorCode::UnsupportedByEngine,
            message: format!("engine '{}' does not support '{}'", engine, capability),
            detail: Some(capability.to_string()),
        }
    }
}
