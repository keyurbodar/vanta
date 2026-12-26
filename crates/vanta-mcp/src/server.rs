use std::{borrow::Cow, sync::Arc};

use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, ErrorCode as RpcErrorCode, Implementation,
        ListResourceTemplatesResult, ListResourcesResult, ListToolsResult, PaginatedRequestParams,
        ProtocolVersion, ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult,
        ResourceContents, ServerCapabilities, ServerConfig, Tool,
    },
    service::RequestContext,
};
use thiserror::Error;
use vanta_proto::{ErrorCode as VantaErrorCode, VantaError};

use crate::{
    catalog::{
        SUPPORTED_PROTOCOL_VERSIONS, build_tool_catalog, extract_command_request,
        response_to_call_tool_result,
    },
    executor::McpCommandExecutor,
    resources::{
        hb_error_to_mcp_error, list_resource_templates, list_static_resources,
        resolve_resource_request,
    },
};

#[derive(Debug, Error)]
pub enum McpServeError {
    #[error("failed to initialize MCP server transport: {0}")]
    Initialize(String),
    #[error("MCP server runtime join error: {0}")]
    Runtime(String),
}

pub struct VantaMcpServer<E> {
    executor: Arc<E>,
    tools: Arc<Vec<Tool>>,
}

impl<E> Clone for VantaMcpServer<E> {
    fn clone(&self) -> Self {
        Self {
            executor: Arc::clone(&self.executor),
            tools: Arc::clone(&self.tools),
        }
    }
}

impl<E> VantaMcpServer<E> {
    pub fn new(executor: E) -> Self {
        Self {
            executor: Arc::new(executor),
            tools: Arc::new(build_tool_catalog()),
        }
    }

    pub fn from_arc(executor: Arc<E>) -> Self {
        Self {
            executor,
            tools: Arc::new(build_tool_catalog()),
        }
    }

    pub fn tools(&self) -> &[Tool] {
        &self.tools
    }
}

pub fn server_config() -> ServerConfig {
    let capabilities = ServerCapabilities::builder()
        .enable_tools()
        .enable_resources()
        .build();

    ServerConfig::new(capabilities)
        .with_protocol_version(ProtocolVersion::V_2025_11_25)
        .with_server_info(Implementation::new("vanta", env!("CARGO_PKG_VERSION")))
        .with_instructions(
            "Vanta MCP server: canonical browser automation tools and session resources.",
        )
}

impl<E: McpCommandExecutor + 'static> ServerHandler for VantaMcpServer<E> {
    fn get_info(&self) -> ServerConfig {
        server_config()
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(SUPPORTED_PROTOCOL_VERSIONS)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items((*self.tools).clone()))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tools.iter().find(|t| t.name == name).cloned()
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let cmd_req = match extract_command_request(&request.name, request.arguments) {
            Ok(req) => req,
            Err(err) if err.code == VantaErrorCode::NotFound => {
                let data = serde_json::to_value(&err).ok();
                return Err(McpError::new(
                    RpcErrorCode::METHOD_NOT_FOUND,
                    err.message,
                    data,
                ));
            }
            Err(err) => {
                let data = serde_json::to_value(&err).ok();
                return Err(McpError::invalid_params(err.message, data));
            }
        };

        let resp = self.executor.execute(cmd_req).await;
        Ok(response_to_call_tool_result(resp).into())
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        Ok(ListResourcesResult::with_all_items(list_static_resources()))
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        Ok(ListResourceTemplatesResult::with_all_items(
            list_resource_templates(),
        ))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        let cmd_req = resolve_resource_request(&request.uri)?;
        let resp = self.executor.execute(cmd_req).await;

        if !resp.ok {
            let hb_err = resp.error.unwrap_or_else(|| {
                VantaError::new(VantaErrorCode::Internal, "resource read failed")
            });
            return Err(hb_error_to_mcp_error(&hb_err));
        }

        let content =
            ResourceContents::text(resp.data_json, request.uri).with_mime_type("application/json");
        Ok(ReadResourceResult::new(vec![content]).into())
    }
}

pub async fn serve_stdio<E: McpCommandExecutor + 'static>(
    executor: E,
) -> Result<(), McpServeError> {
    let server = VantaMcpServer::new(executor);
    let running = server
        .serve(rmcp::transport::stdio())
        .await
        .map_err(|err| McpServeError::Initialize(err.to_string()))?;

    running
        .waiting()
        .await
        .map_err(|err| McpServeError::Runtime(err.to_string()))?;

    Ok(())
}
