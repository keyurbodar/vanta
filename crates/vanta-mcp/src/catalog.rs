use std::sync::Arc;

use rmcp::model::{CallToolResult, JsonObject, ProtocolVersion, Tool, ToolAnnotations};
use serde_json::{Map, Value, json};
use vanta_proto::{
    CommandRequest, CommandResponse, CommandSpec, ErrorCode, VantaError, canonical_commands,
    find_command,
};

pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;

pub const PROTOCOL_VERSION_2025_11_25: &str = "2025-11-25";

pub const PROTOCOL_VERSION_2026_07_28: &str = "2026-07-28";

pub const SUPPORTED_PROTOCOL_VERSIONS: &[ProtocolVersion] =
    &[ProtocolVersion::V_2025_11_25, ProtocolVersion::V_2026_07_28];

pub fn negotiate_version(requested: Option<&str>) -> ProtocolVersion {
    match requested {
        Some(PROTOCOL_VERSION_2026_07_28) => ProtocolVersion::V_2026_07_28,
        Some(PROTOCOL_VERSION_2025_11_25) => ProtocolVersion::V_2025_11_25,
        _ => ProtocolVersion::V_2025_11_25,
    }
}

pub fn build_tool_catalog() -> Vec<Tool> {
    canonical_commands()
        .iter()
        .filter(|spec| spec.expose_mcp && spec.name != "plugin")
        .map(command_spec_to_tool)
        .collect()
}

pub fn find_mcp_tool(name: &str) -> Option<Tool> {
    if name == "plugin" {
        return None;
    }
    let spec = find_command(name)?;
    if !spec.expose_mcp {
        return None;
    }
    Some(command_spec_to_tool(spec))
}

fn command_spec_to_tool(spec: &CommandSpec) -> Tool {
    let schema = augment_input_schema(spec.input_schema_json);
    let annotations = ToolAnnotations::new()
        .read_only(!spec.mutates_page)
        .destructive(spec.mutates_page)
        .open_world(true);

    Tool::new(spec.name, spec.summary, Arc::new(schema)).with_annotations(annotations)
}

fn augment_input_schema(schema_json: &str) -> JsonObject {
    let mut root = match serde_json::from_str::<Value>(schema_json) {
        Ok(Value::Object(map)) => map,
        _ => {
            let mut fallback = Map::new();
            fallback.insert("type".to_string(), Value::String("object".to_string()));
            fallback
        }
    };

    root.entry("type".to_string())
        .or_insert_with(|| Value::String("object".to_string()));

    let props_value = root
        .entry("properties".to_string())
        .or_insert_with(|| Value::Object(Map::new()));

    if !props_value.is_object() {
        *props_value = Value::Object(Map::new());
    }

    if let Some(props) = props_value.as_object_mut() {
        props.entry("session_id".to_string()).or_insert_with(|| {
            json!({
                "type": "string",
                "description": "Optional target session ID (defaults to active session)"
            })
        });
        props.entry("timeout_ms".to_string()).or_insert_with(|| {
            json!({
                "type": "integer",
                "minimum": 1,
                "description": "Optional command timeout in milliseconds"
            })
        });
    }

    root
}

pub fn extract_command_request(
    tool_name: &str,
    arguments: Option<JsonObject>,
) -> Result<CommandRequest, VantaError> {
    if tool_name == "plugin" {
        return Err(VantaError::new(
            ErrorCode::NotFound,
            "unknown MCP tool 'plugin'",
        ));
    }

    let spec = find_command(tool_name)
        .filter(|spec| spec.expose_mcp)
        .ok_or_else(|| {
            VantaError::new(
                ErrorCode::NotFound,
                format!("unknown MCP tool '{tool_name}'"),
            )
        })?;

    let mut args = arguments.unwrap_or_default();

    let session_id = match args.remove("session_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) if !id.is_empty() => Some(id),
        Some(Value::String(_)) => {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "'session_id' must be a non-empty string",
            ));
        }
        Some(_) => {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "'session_id' must be a string",
            ));
        }
    };

    let timeout_ms = match args.remove("timeout_ms") {
        None | Some(Value::Null) => DEFAULT_TIMEOUT_MS,
        Some(Value::Number(num)) => match num.as_u64() {
            Some(ms) if ms > 0 => ms,
            _ => {
                return Err(VantaError::new(
                    ErrorCode::InvalidArgument,
                    "'timeout_ms' must be a positive integer",
                ));
            }
        },
        Some(_) => {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "'timeout_ms' must be a positive integer",
            ));
        }
    };

    let args_json = serde_json::to_string(&Value::Object(args)).map_err(|err| {
        VantaError::with_detail(
            ErrorCode::Internal,
            "failed to serialize tool arguments",
            err.to_string(),
        )
    })?;

    Ok(CommandRequest {
        session_id,
        command: spec.name.to_string(),
        args_json,
        timeout_ms,
    })
}

pub fn wrap_structured_result(data_json: &str) -> Value {
    let parsed = match serde_json::from_str::<Value>(data_json) {
        Ok(val) => val,
        Err(_) => Value::String(data_json.to_string()),
    };

    match parsed {
        Value::Object(map) => Value::Object(map),
        other => json!({ "result": other }),
    }
}

pub fn response_to_call_tool_result(resp: CommandResponse) -> CallToolResult {
    if resp.ok {
        let structured = wrap_structured_result(&resp.data_json);
        CallToolResult::structured(structured)
    } else {
        let hb_err = resp
            .error
            .unwrap_or_else(|| VantaError::new(ErrorCode::Internal, "command execution failed"));
        let err_value = serde_json::to_value(&hb_err).unwrap_or_else(|_| {
            json!({
                "code": "internal",
                "message": hb_err.message,
                "detail": hb_err.detail,
            })
        });
        CallToolResult::structured_error(err_value)
    }
}
