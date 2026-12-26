use crate::ControlPlane;
use crate::dispatch::{is_control_command, to_json};
use crate::error::invalid;
use serde_json::Value;
use std::sync::Arc;
use tokio::runtime::Handle;
use vanta_mcp::{DEFAULT_TIMEOUT_MS, McpCommandExecutor};
use vanta_proto::{CommandRequest, CommandResponse, ErrorCode, VantaError};
use vanta_script::{BatchPlan, ScriptExecutor, ScriptLimits, run_batch};

struct StepRunner {
    ctl: Arc<ControlPlane>,
    session_id: Option<String>,
    runtime: Handle,
}

impl ScriptExecutor for StepRunner {
    fn execute(&mut self, command: &str, args_json: &str) -> CommandResponse {
        let refusal = match command {
            "run" | "script" | "batch" => Some("cannot be used inside a batch"),

            "auth" => Some("must be sent on its own"),
            _ => None,
        };
        if let Some(refusal) = refusal {
            let message = format!("'{command}' {refusal}");
            return CommandResponse::err(VantaError::new(ErrorCode::PolicyDenied, message), 0);
        }
        self.runtime.block_on(self.ctl.execute(CommandRequest {
            session_id: self.session_id.clone(),
            command: command.to_owned(),
            args_json: args_json.to_owned(),
            timeout_ms: DEFAULT_TIMEOUT_MS,
        }))
    }
}

pub(crate) fn needs_control_plane(request: &CommandRequest) -> bool {
    serde_json::from_str::<Value>(&request.args_json).is_ok_and(|args| {
        args["steps"].as_array().is_some_and(|steps| {
            steps
                .iter()
                .any(|step| step["command"].as_str().is_some_and(is_control_command))
        })
    })
}

impl ControlPlane {
    pub(crate) async fn run_mixed_batch(
        &self,
        request: &CommandRequest,
    ) -> Result<Value, VantaError> {
        let mut args: Value = serde_json::from_str(&request.args_json)
            .map_err(|e| invalid(format!("arguments are not a JSON object: {e}")))?;
        let plan: BatchPlan = serde_json::from_value(args["steps"].take())
            .map_err(|e| invalid(format!("invalid batch steps: {e}")))?;
        let session_id = request.session_id.clone();
        let result = self
            .detached(async move |ctl| {
                let mut runner = StepRunner {
                    ctl,
                    session_id,
                    runtime: Handle::current(),
                };
                let run = move || run_batch(&plan, &ScriptLimits::default(), &mut runner);
                tokio::task::spawn_blocking(run).await.map_err(|e| {
                    VantaError::with_detail(ErrorCode::Internal, "batch failed", e.to_string())
                })
            })
            .await?;
        to_json(result)
    }
}
