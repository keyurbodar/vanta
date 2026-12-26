use mlua::{Lua, LuaSerdeExt, SerializeOptions, Table, Value as LuaValue};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use vanta_proto::{ErrorCode, VantaError};

const MAX_DEPTH: usize = 64;
const NODE_COST: usize = size_of::<Value>();

const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_992.0;

pub(crate) struct JsonBudget(usize);

impl JsonBudget {
    pub(crate) fn new(bytes: usize) -> Self {
        Self(bytes)
    }

    pub(crate) fn charge(&mut self, bytes: usize) -> Result<(), VantaError> {
        self.0 = self.0.checked_sub(bytes).ok_or_else(|| {
            VantaError::new(
                ErrorCode::LimitExceeded,
                "command arguments and results exceed the memory limit",
            )
        })?;
        Ok(())
    }

    pub(crate) fn text(&mut self, text: &mlua::String) -> Result<String, VantaError> {
        let bytes = text.as_bytes();
        self.charge(bytes.len())?;
        std::str::from_utf8(&bytes)
            .map(str::to_owned)
            .map_err(|_| invalid("strings passed to the host must be valid UTF-8"))
    }
}

fn invalid(message: impl Into<String>) -> VantaError {
    VantaError::new(ErrorCode::InvalidArgument, message)
}

pub(crate) fn json_to_lua(lua: &Lua, value: &Value) -> mlua::Result<LuaValue> {
    let options = SerializeOptions::new()
        .serialize_none_to_null(false)
        .serialize_unit_to_null(false);
    lua.to_value_with(value, options)
}

pub(crate) fn lua_to_json(
    lua: &Lua,
    value: &LuaValue,
    budget: &mut JsonBudget,
) -> Result<Value, VantaError> {
    convert(lua, value, budget, 0)
}

fn convert(
    lua: &Lua,
    value: &LuaValue,
    budget: &mut JsonBudget,
    depth: usize,
) -> Result<Value, VantaError> {
    if depth > MAX_DEPTH {
        return Err(invalid(format!(
            "table is recursive or nested more than {MAX_DEPTH} levels deep"
        )));
    }
    budget.charge(NODE_COST)?;
    match value {
        LuaValue::Nil => Ok(Value::Null),
        LuaValue::Boolean(b) => Ok(Value::Bool(*b)),
        LuaValue::Integer(i) => Ok(Value::from(*i)),
        LuaValue::Number(n) => number(*n),
        LuaValue::String(s) => budget.text(s).map(Value::String),
        LuaValue::Table(t) => table(lua, t, budget, depth),
        other => Err(invalid(format!(
            "cannot convert a Lua {} to JSON",
            other.type_name()
        ))),
    }
}

fn number(n: f64) -> Result<Value, VantaError> {
    if n.fract() == 0.0 && n.abs() < MAX_SAFE_INTEGER {
        return Ok(Value::from(n as i64));
    }
    serde_json::Number::from_f64(n)
        .map(Value::Number)
        .ok_or_else(|| invalid("NaN and infinity cannot be represented in JSON"))
}

fn table(
    lua: &Lua,
    table: &Table,
    budget: &mut JsonBudget,
    depth: usize,
) -> Result<Value, VantaError> {
    let mut items = BTreeMap::new();
    let mut fields = Map::new();
    for pair in table.pairs::<LuaValue, LuaValue>() {
        let (key, value) = pair.map_err(|e| invalid(e.to_string()))?;
        let value = convert(lua, &value, budget, depth + 1)?;
        match key {
            LuaValue::Integer(i) if i >= 1 => {
                items.insert(i, value);
            }
            LuaValue::String(s) => {
                fields.insert(budget.text(&s)?, value);
            }
            _ => return Err(invalid("table keys must be strings or positive integers")),
        }
    }
    if items.is_empty() {
        let is_array = fields.is_empty() && table.metatable() == Some(lua.array_metatable());
        return Ok(if is_array {
            Value::Array(Vec::new())
        } else {
            Value::Object(fields)
        });
    }
    if !fields.is_empty() {
        return Err(invalid("table mixes array items and named fields"));
    }

    let mut array = Vec::with_capacity(items.len());
    let mut next = 1;
    for (index, value) in items {
        while next < index {
            budget.charge(NODE_COST)?;
            array.push(Value::Null);
            next += 1;
        }
        array.push(value);
        next = index.saturating_add(1);
    }
    Ok(Value::Array(array))
}
