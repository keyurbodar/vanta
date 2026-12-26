use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Instant;
use vanta_proto::{CommandResponse, ErrorCode, VantaError};

pub trait ScriptExecutor {
    fn execute(&mut self, command: &str, args_json: &str) -> CommandResponse;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceEntry {
    pub step: usize,
    pub tool: String,
    pub args_json: String,
    pub ok: bool,
    pub duration_ms: u64,
    pub error: Option<VantaError>,
}

pub fn trace_to_jsonl(trace: &[TraceEntry]) -> String {
    trace
        .iter()
        .filter_map(|entry| serde_json::to_string(entry).ok())
        .fold(String::new(), |mut out, line| {
            out.push_str(&line);
            out.push('\n');
            out
        })
}

pub(crate) fn dispatch(
    trace: &mut Vec<TraceEntry>,
    executor: &mut dyn ScriptExecutor,
    tool: &str,
    args_json: String,
    accepted: Result<(), VantaError>,
) -> Result<Value, VantaError> {
    let started = Instant::now();
    let outcome = accepted.and_then(|()| decode(executor.execute(tool, &args_json)));
    trace.push(TraceEntry {
        step: trace.len(),
        tool: tool.to_owned(),
        args_json,
        ok: outcome.is_ok(),
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        error: outcome.as_ref().err().cloned(),
    });
    outcome
}

fn decode(response: CommandResponse) -> Result<Value, VantaError> {
    if !response.ok {
        return Err(response.error.unwrap_or_else(|| {
            VantaError::new(
                ErrorCode::Internal,
                "command failed without reporting an error",
            )
        }));
    }
    serde_json::from_str(&response.data_json).map_err(|e| {
        VantaError::with_detail(
            ErrorCode::Internal,
            "command returned invalid JSON",
            e.to_string(),
        )
    })
}
