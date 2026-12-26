use serde_json::Value;
use vanta_proto::{ErrorCode, VantaError};

pub(crate) fn invalid(message: impl Into<String>) -> VantaError {
    VantaError::new(ErrorCode::InvalidArgument, message)
}

pub(crate) fn not_ready(message: impl Into<String>) -> VantaError {
    VantaError::new(ErrorCode::NotReady, message)
}

pub(crate) fn not_found(message: impl Into<String>) -> VantaError {
    VantaError::new(ErrorCode::NotFound, message)
}

pub(crate) fn field<'a>(args: &'a Value, names: &[&str]) -> Option<&'a Value> {
    names
        .iter()
        .find_map(|name| args.get(name).filter(|value| !value.is_null()))
}

pub(crate) fn text<'a>(args: &'a Value, names: &[&str]) -> Option<&'a str> {
    field(args, names).and_then(Value::as_str)
}

pub(crate) fn required<'a>(args: &'a Value, names: &[&str]) -> Result<&'a str, VantaError> {
    text(args, names).ok_or_else(|| invalid(format!("missing string '{}'", names[0])))
}

pub(crate) fn flag(args: &Value, names: &[&str]) -> bool {
    field(args, names).and_then(Value::as_bool).unwrap_or(false)
}

pub(crate) fn number(args: &Value, names: &[&str]) -> Option<f64> {
    let value = field(args, names)?;
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .filter(|n: &f64| n.is_finite())
}

pub(crate) fn unsigned(args: &Value, names: &[&str]) -> Option<u64> {
    number(args, names)
        .filter(|n| *n >= 0.0)
        .map(|n| n.round() as u64)
}

pub(crate) fn strings(args: &Value, names: &[&str]) -> Vec<String> {
    match field(args, names) {
        Some(Value::String(one)) => vec![one.clone()],
        Some(Value::Array(many)) => many
            .iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    }
}

pub(crate) const TARGET: &[&str] = &["target", "selector", "ref"];

pub(crate) fn target(args: &Value) -> Result<&str, VantaError> {
    text(args, TARGET)
        .filter(|target| !target.trim().is_empty())
        .ok_or_else(|| invalid("missing 'target'"))
}

pub(crate) fn unknown_action(command: &str, action: &str, known: &str) -> VantaError {
    invalid(format!(
        "unknown {command} action '{action}' (expected {known})"
    ))
}
