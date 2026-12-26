use std::collections::BTreeSet;
use std::time::Duration;
use vanta_proto::{CommandSpec, ErrorCode, VantaError, find_command};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptLimits {
    pub max_memory_bytes: usize,

    pub max_instructions: u64,

    pub max_tool_calls: usize,

    pub max_vm_time: Duration,

    pub allowed_tools: Option<BTreeSet<String>>,
}

impl Default for ScriptLimits {
    fn default() -> Self {
        Self {
            max_memory_bytes: 64 * 1024 * 1024,
            max_instructions: 10_000_000,
            max_tool_calls: 100,
            max_vm_time: Duration::from_secs(10),
            allowed_tools: None,
        }
    }
}

impl ScriptLimits {
    pub fn with_allowed_tools<I, S>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.allowed_tools = Some(tools.into_iter().map(Into::into).collect());
        self
    }

    pub(crate) fn authorize(&self, name: &str) -> Result<&'static CommandSpec, VantaError> {
        let spec = find_command(name).ok_or_else(|| {
            VantaError::new(ErrorCode::NotFound, format!("unknown command '{name}'"))
        })?;
        if matches!(spec.name, "batch" | "run") {
            return Err(VantaError::new(
                ErrorCode::PolicyDenied,
                format!("'{name}' cannot be nested inside a script or batch"),
            ));
        }
        if let Some(allowed) = &self.allowed_tools
            && !allowed.contains(name)
        {
            return Err(VantaError::new(
                ErrorCode::PolicyDenied,
                format!("command '{name}' is not in the --tools allowlist"),
            ));
        }
        Ok(spec)
    }
}
