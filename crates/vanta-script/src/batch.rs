use crate::convert::JsonBudget;
use crate::dispatch::{ScriptExecutor, TraceEntry, dispatch};
use crate::limits::ScriptLimits;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use vanta_proto::{ErrorCode, VantaError};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchStep {
    pub command: String,
    #[serde(default)]
    pub args: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save_as: Option<String>,
    #[serde(default)]
    pub continue_on_error: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BatchPlan {
    pub steps: Vec<BatchStep>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchResult {
    pub ok: bool,

    pub results: Vec<Value>,
    pub trace: Vec<TraceEntry>,
    pub tool_calls_used: usize,
    pub error: Option<VantaError>,
}

pub fn parse_batch_plan(json: &str) -> Result<BatchPlan, VantaError> {
    serde_json::from_str(json).map_err(|e| {
        VantaError::with_detail(
            ErrorCode::InvalidArgument,
            "invalid batch plan",
            e.to_string(),
        )
    })
}

impl BatchPlan {
    pub fn validate(&self, limits: &ScriptLimits) -> Result<(), VantaError> {
        if self.steps.is_empty() {
            return Err(invalid("batch plan has no steps"));
        }
        if self.steps.len() > limits.max_tool_calls {
            return Err(VantaError::new(
                ErrorCode::LimitExceeded,
                format!(
                    "batch has {} steps but the limit is {} tool calls",
                    self.steps.len(),
                    limits.max_tool_calls
                ),
            ));
        }
        let mut saved = BTreeSet::new();
        for (index, step) in self.steps.iter().enumerate() {
            validate_step(index, step, limits, &saved).map_err(|error| VantaError {
                message: format!("step {index}: {}", error.message),
                ..error
            })?;
            saved.extend(step.save_as.as_deref());
        }
        Ok(())
    }
}

fn validate_step(
    index: usize,
    step: &BatchStep,
    limits: &ScriptLimits,
    saved: &BTreeSet<&str>,
) -> Result<(), VantaError> {
    limits.authorize(&step.command)?;
    if let Some(key) = &step.save_as
        && !is_key(key)
    {
        return Err(invalid(format!(
            "save_as '{key}' must be letters, digits, '_' or '-'"
        )));
    }
    step.args
        .values()
        .try_for_each(|value| check_references(value, index, saved))
}

fn check_references(value: &Value, index: usize, saved: &BTreeSet<&str>) -> Result<(), VantaError> {
    match value {
        Value::String(text) => {
            let mut rest = text.as_str();
            while let Some(found) = next_reference(rest) {
                match found.reference {
                    Reference::Prev if index == 0 => {
                        return Err(invalid("{{prev}} has no previous step"));
                    }
                    Reference::Var(key) if !saved.contains(key) => {
                        return Err(invalid(format!(
                            "{{{{vars.{key}}}}} is not saved by an earlier step"
                        )));
                    }
                    _ => rest = found.after,
                }
            }
            Ok(())
        }
        Value::Array(items) => items
            .iter()
            .try_for_each(|item| check_references(item, index, saved)),
        Value::Object(fields) => fields
            .values()
            .try_for_each(|field| check_references(field, index, saved)),
        _ => Ok(()),
    }
}

pub fn run_batch(
    plan: &BatchPlan,
    limits: &ScriptLimits,
    executor: &mut dyn ScriptExecutor,
) -> BatchResult {
    let mut results = Vec::new();
    let mut trace = Vec::new();
    let error = plan
        .validate(limits)
        .and_then(|()| run_steps(plan, limits, executor, &mut results, &mut trace))
        .err();
    BatchResult {
        ok: error.is_none(),
        results,
        tool_calls_used: trace.len(),
        trace,
        error,
    }
}

fn run_steps(
    plan: &BatchPlan,
    limits: &ScriptLimits,
    executor: &mut dyn ScriptExecutor,
    results: &mut Vec<Value>,
    trace: &mut Vec<TraceEntry>,
) -> Result<(), VantaError> {
    let mut budget = JsonBudget::new(limits.max_memory_bytes);
    let mut outputs = Outputs::default();
    for step in &plan.steps {
        let (args, accepted) = match outputs.render_fields(&step.args, &mut budget) {
            Ok(args) => (args, Ok(())),
            Err(error) => (step.args.clone(), Err(error)),
        };
        let args_json = Value::Object(args).to_string();
        let outcome = dispatch(trace, executor, &step.command, args_json, accepted);
        let (output, error) = match outcome {
            Ok(value) => (Some(value), None),
            Err(error) => (None, Some(error)),
        };
        results.push(output.clone().unwrap_or(Value::Null));
        if let Some(key) = &step.save_as {
            outputs.vars.insert(key.clone(), output.clone());
        }
        outputs.prev = output;
        if let Some(error) = error
            && !step.continue_on_error
        {
            return Err(error);
        }
    }
    Ok(())
}

#[derive(Default)]
struct Outputs {
    prev: Option<Value>,
    vars: BTreeMap<String, Option<Value>>,
}

impl Outputs {
    fn resolve(&self, reference: Reference<'_>) -> Result<&Value, VantaError> {
        let (value, name) = match reference {
            Reference::Prev => (self.prev.as_ref(), "prev".to_owned()),
            Reference::Var(key) => (
                self.vars.get(key).and_then(Option::as_ref),
                format!("vars.{key}"),
            ),
        };
        value.ok_or_else(|| {
            VantaError::new(
                ErrorCode::NotFound,
                format!("{{{{{name}}}}} has no value because its step failed"),
            )
        })
    }

    fn render(&self, value: &Value, budget: &mut JsonBudget) -> Result<Value, VantaError> {
        Ok(match value {
            Value::String(text) => self.render_text(text, budget)?,
            Value::Array(items) => Value::Array(
                items
                    .iter()
                    .map(|item| self.render(item, budget))
                    .collect::<Result<_, _>>()?,
            ),
            Value::Object(fields) => Value::Object(self.render_fields(fields, budget)?),
            other => other.clone(),
        })
    }

    fn render_fields(
        &self,
        fields: &Map<String, Value>,
        budget: &mut JsonBudget,
    ) -> Result<Map<String, Value>, VantaError> {
        fields
            .iter()
            .map(|(key, value)| Ok((key.clone(), self.render(value, budget)?)))
            .collect()
    }

    fn render_text(&self, text: &str, budget: &mut JsonBudget) -> Result<Value, VantaError> {
        let mut out = String::new();
        let mut rest = text;
        while let Some(found) = next_reference(rest) {
            let value = self.resolve(found.reference)?;
            let rendered = match value {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            budget.charge(rendered.len())?;
            if found.before.is_empty() && found.after.is_empty() && out.is_empty() {
                return Ok(value.clone());
            }
            out.push_str(found.before);
            out.push_str(&rendered);
            rest = found.after;
        }
        out.push_str(rest);
        Ok(Value::String(out))
    }
}

#[derive(Clone, Copy)]
enum Reference<'a> {
    Prev,
    Var(&'a str),
}

struct Found<'a> {
    before: &'a str,
    reference: Reference<'a>,
    after: &'a str,
}

fn next_reference(text: &str) -> Option<Found<'_>> {
    let mut from = 0;
    loop {
        let close = from + text[from..].find("}}")?;
        if let Some(open) = text[from..close].rfind("{{") {
            let open = from + open;
            if let Some(reference) = parse_reference(text[open + 2..close].trim()) {
                return Some(Found {
                    before: &text[..open],
                    reference,
                    after: &text[close + 2..],
                });
            }
        }
        from = close + 2;
    }
}

fn parse_reference(inner: &str) -> Option<Reference<'_>> {
    if inner == "prev" {
        return Some(Reference::Prev);
    }
    inner
        .strip_prefix("vars.")
        .filter(|key| is_key(key))
        .map(Reference::Var)
}

fn is_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn invalid(message: impl Into<String>) -> VantaError {
    VantaError::new(ErrorCode::InvalidArgument, message)
}
