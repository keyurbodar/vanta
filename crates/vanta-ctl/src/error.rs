use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;
use vanta_proto::{ErrorCode, VantaError};

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub error: VantaError,
}

impl ApiError {
    pub(crate) fn forbidden(message: &str) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            error: VantaError::new(ErrorCode::AuthFailed, message),
        }
    }
}

pub(crate) fn status_for(code: ErrorCode) -> StatusCode {
    match code {
        ErrorCode::InvalidArgument => StatusCode::BAD_REQUEST,
        ErrorCode::AuthFailed => StatusCode::UNAUTHORIZED,
        ErrorCode::ReadOnlyViolation | ErrorCode::PolicyDenied | ErrorCode::SsrfBlocked => {
            StatusCode::FORBIDDEN
        }
        ErrorCode::NotFound => StatusCode::NOT_FOUND,
        ErrorCode::AlreadyExists | ErrorCode::LeaseConflict | ErrorCode::HumanTakeoverActive => {
            StatusCode::CONFLICT
        }
        ErrorCode::UnsupportedByEngine => StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::NotReady | ErrorCode::LimitExceeded => StatusCode::SERVICE_UNAVAILABLE,
        ErrorCode::TargetCrashed | ErrorCode::TransportFailed => StatusCode::BAD_GATEWAY,
        ErrorCode::Timeout => StatusCode::GATEWAY_TIMEOUT,
        ErrorCode::Internal => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

impl From<VantaError> for ApiError {
    fn from(error: VantaError) -> Self {
        Self {
            status: status_for(error.code),
            error,
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if self.status.is_server_error() {
            tracing::warn!(status = %self.status, error = ?self.error, "request failed");
        }
        (self.status, Json(json!({ "error": self.error }))).into_response()
    }
}

pub(crate) fn invalid(message: impl Into<String>) -> VantaError {
    VantaError::new(ErrorCode::InvalidArgument, message)
}

pub(crate) fn not_found(kind: &str, name: &str) -> VantaError {
    VantaError::new(ErrorCode::NotFound, format!("{kind} '{name}' not found"))
}
