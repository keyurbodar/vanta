use crate::{executor::McpCommandExecutor, server::VantaMcpServer};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::never::NeverSessionManager,
};
use std::sync::Arc;

pub type McpHttpService<E> = StreamableHttpService<VantaMcpServer<E>, NeverSessionManager>;

pub fn streamable_http_service<E: McpCommandExecutor + 'static>(
    executor: Arc<E>,
) -> McpHttpService<E> {
    let server = VantaMcpServer::from_arc(executor);
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .disable_allowed_hosts();
    StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(NeverSessionManager::default()),
        config,
    )
}
