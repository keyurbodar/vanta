use rmcp::{
    ErrorData as McpError,
    model::{ErrorCode as RpcErrorCode, Resource, ResourceTemplate},
};
use vanta_proto::{CommandRequest, ErrorCode as VantaErrorCode, VantaError};

use crate::catalog::DEFAULT_TIMEOUT_MS;

pub const RESOURCE_URI_SESSIONS: &str = "vanta://sessions";

pub const RESOURCE_URI_ACTIVE_SNAPSHOT: &str = "vanta://sessions/active/snapshot";

pub const RESOURCE_TEMPLATE_SESSION_SNAPSHOT: &str = "vanta://sessions/{id}/snapshot";

const SESSION_SNAPSHOT_PREFIX: &str = "vanta://sessions/";
const SESSION_SNAPSHOT_SUFFIX: &str = "/snapshot";

pub fn list_static_resources() -> Vec<Resource> {
    vec![
        Resource::new(RESOURCE_URI_SESSIONS, "sessions")
            .with_title("Vanta Sessions")
            .with_description("List active and recent Vanta browser sessions")
            .with_mime_type("application/json"),
        Resource::new(RESOURCE_URI_ACTIVE_SNAPSHOT, "active-session-snapshot")
            .with_title("Active Session Snapshot")
            .with_description("AXTree snapshot with @eN refs for the active browser session")
            .with_mime_type("application/json"),
    ]
}

pub fn list_resource_templates() -> Vec<ResourceTemplate> {
    vec![
        ResourceTemplate::new(RESOURCE_TEMPLATE_SESSION_SNAPSHOT, "session-snapshot")
            .with_title("Session Snapshot")
            .with_description("AXTree snapshot with @eN refs for a specific browser session")
            .with_mime_type("application/json"),
    ]
}

pub fn resolve_resource_request(uri: &str) -> Result<CommandRequest, McpError> {
    if uri == RESOURCE_URI_SESSIONS {
        return Ok(CommandRequest {
            session_id: None,
            command: "session".to_string(),
            args_json: r#"{"action":"list"}"#.to_string(),
            timeout_ms: DEFAULT_TIMEOUT_MS,
        });
    }

    if uri == RESOURCE_URI_ACTIVE_SNAPSHOT {
        return Ok(CommandRequest {
            session_id: None,
            command: "snapshot".to_string(),
            args_json: "{}".to_string(),
            timeout_ms: DEFAULT_TIMEOUT_MS,
        });
    }

    if let Some(rest) = uri.strip_prefix(SESSION_SNAPSHOT_PREFIX)
        && let Some(session_id) = rest.strip_suffix(SESSION_SNAPSHOT_SUFFIX)
        && !session_id.is_empty()
        && !session_id.contains('/')
    {
        return Ok(CommandRequest {
            session_id: Some(session_id.to_string()),
            command: "snapshot".to_string(),
            args_json: "{}".to_string(),
            timeout_ms: DEFAULT_TIMEOUT_MS,
        });
    }

    Err(McpError::resource_not_found(
        format!("unknown Vanta resource URI: '{uri}'"),
        Some(serde_json::json!({ "uri": uri })),
    ))
}

pub fn hb_error_to_mcp_error(err: &VantaError) -> McpError {
    let code = match err.code {
        VantaErrorCode::InvalidArgument => RpcErrorCode::INVALID_PARAMS,
        VantaErrorCode::NotFound => RpcErrorCode::RESOURCE_NOT_FOUND,
        _ => RpcErrorCode::INTERNAL_ERROR,
    };

    let data = serde_json::to_value(err).ok();
    McpError::new(code, err.message.clone(), data)
}
