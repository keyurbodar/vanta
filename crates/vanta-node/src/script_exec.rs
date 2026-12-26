use crate::runtime::NodeRuntime;
use vanta_proto::{CommandRequest, CommandResponse, ErrorCode, VantaError};
use vanta_script::ScriptExecutor;

const DEFAULT_SCRIPT_CMD_TIMEOUT_MS: u64 = 15_000;

pub struct NodeScriptExecutor {
    runtime: NodeRuntime,
    session_id: Option<String>,
}

impl NodeScriptExecutor {
    pub fn new(runtime: NodeRuntime, session_id: Option<String>) -> Self {
        Self {
            runtime,
            session_id,
        }
    }
}

impl ScriptExecutor for NodeScriptExecutor {
    fn execute(&mut self, command: &str, args_json: &str) -> CommandResponse {
        if matches!(command, "run" | "script" | "batch") {
            return CommandResponse::err(
                VantaError::new(
                    ErrorCode::InvalidArgument,
                    format!("'{command}' cannot be used inside a script or batch"),
                ),
                0,
            );
        }
        let req = CommandRequest {
            session_id: self.session_id.clone(),
            command: command.to_owned(),
            args_json: args_json.to_owned(),
            timeout_ms: DEFAULT_SCRIPT_CMD_TIMEOUT_MS,
        };
        self.runtime.execute_command_sync(&req)
    }
}
