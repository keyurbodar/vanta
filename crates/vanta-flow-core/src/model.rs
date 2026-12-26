use serde::{Deserialize, Serialize};

pub const FLOW_SPEC_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FlowHeader {
    pub name: String,
    pub value: String,
}

impl FlowHeader {
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FlowParam {
    pub name: String,
    pub required: bool,
    pub default_value: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlowStep {
    pub id: String,
    pub method: String,
    pub url_template: String,
    pub headers: Vec<FlowHeader>,
    pub body_template: Option<String>,
    pub content_type: Option<String>,
    pub expected_status: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlowSpec {
    pub version: u32,
    pub name: String,
    pub description: Option<String>,
    pub origin: Option<String>,
    pub params: Vec<FlowParam>,
    pub steps: Vec<FlowStep>,
    pub stripped_telemetry_count: usize,
    pub redacted_credential_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarCaptureEntry {
    pub method: String,
    pub url: String,
    pub headers: Vec<FlowHeader>,
    pub body: Option<String>,
    pub status: Option<u16>,
    pub resource_type: Option<String>,
    pub timestamp_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TypedInput {
    pub name: String,
    pub value: String,
}

impl TypedInput {
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedStep {
    pub step_id: String,
    pub method: String,
    pub url: String,
    pub headers: Vec<FlowHeader>,
    pub body: Option<String>,
}
