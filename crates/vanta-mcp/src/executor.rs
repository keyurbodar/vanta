use async_trait::async_trait;
use std::sync::Arc;
use vanta_proto::{CommandRequest, CommandResponse};

#[async_trait]
pub trait McpCommandExecutor: Send + Sync {
    async fn execute(&self, req: CommandRequest) -> CommandResponse;
}

#[async_trait]
impl<E: McpCommandExecutor + ?Sized> McpCommandExecutor for Arc<E> {
    async fn execute(&self, req: CommandRequest) -> CommandResponse {
        (**self).execute(req).await
    }
}
