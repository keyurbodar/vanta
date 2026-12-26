#![forbid(unsafe_code)]

pub mod catalog;
pub mod executor;
pub mod http;
pub mod resources;
pub mod server;

pub use async_trait::async_trait;
pub use catalog::{
    DEFAULT_TIMEOUT_MS, PROTOCOL_VERSION_2025_11_25, PROTOCOL_VERSION_2026_07_28,
    SUPPORTED_PROTOCOL_VERSIONS, build_tool_catalog, extract_command_request, find_mcp_tool,
    negotiate_version, response_to_call_tool_result, wrap_structured_result,
};
pub use executor::McpCommandExecutor;
pub use http::{McpHttpService, streamable_http_service};
pub use resources::{
    RESOURCE_TEMPLATE_SESSION_SNAPSHOT, RESOURCE_URI_ACTIVE_SNAPSHOT, RESOURCE_URI_SESSIONS,
    hb_error_to_mcp_error, list_resource_templates, list_static_resources,
    resolve_resource_request,
};
pub use server::{McpServeError, VantaMcpServer, serve_stdio};
