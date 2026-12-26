use crate::budget::Budget;
use crate::convert::{JsonBudget, json_to_lua, lua_to_json};
use crate::dispatch::{ScriptExecutor, TraceEntry, dispatch};
use crate::limits::ScriptLimits;
use crate::pattern::{Capture, PatternError, Search, search};
use mlua::{
    ChunkMode, Function, HookTriggers, IntoLua, Lua, LuaOptions, MultiValue, StdLib, Table,
    Value as LuaValue, VmState,
};
use serde::{Deserialize, Serialize};
use std::rc::Rc;
use std::time::Instant;
use vanta_proto::{ErrorCode, VantaError};

const PRELUDE: &str = include_str!("prelude.lua");
const HOOK_INTERVAL: u32 = 1000;

const STEPS_PER_INSTRUCTION: u64 = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptResult {
    pub ok: bool,

    pub value_json: String,
    pub trace: Vec<TraceEntry>,

    pub instructions_used: u64,
    pub tool_calls_used: usize,
    pub error: Option<VantaError>,
}

pub fn run_script(
    source: &str,
    limits: &ScriptLimits,
    executor: &mut dyn ScriptExecutor,
) -> ScriptResult {
    let budget = Rc::new(Budget::new(limits));
    let mut host = Host {
        limits,
        executor,
        budget: Rc::clone(&budget),
        json: JsonBudget::new(limits.max_memory_bytes),
        trace: Vec::new(),
    };
    let outcome = evaluate(source, &mut host);

    let outcome = match budget.exhausted() {
        Some(error) => Err(error),
        None => outcome,
    };
    let (value_json, error) = match outcome {
        Ok(value) => (value, None),
        Err(error) => ("null".to_owned(), Some(error)),
    };
    ScriptResult {
        ok: error.is_none(),
        value_json,
        instructions_used: budget.used(),
        tool_calls_used: host.trace.len(),
        trace: host.trace,
        error,
    }
}

fn evaluate(source: &str, host: &mut Host<'_>) -> Result<String, VantaError> {
    let libraries = StdLib::TABLE | StdLib::STRING | StdLib::MATH | StdLib::UTF8;

    let options = LuaOptions::new().catch_rust_panics(false);
    let lua = Lua::new_with(libraries, options).map_err(|e| to_hb_error(&e))?;
    let budget = Rc::clone(&host.budget);
    let limits = host.limits;

    let value = lua
        .scope(|scope| {
            let cmd =
                scope.create_function_mut(|lua, (name, args): (mlua::String, Option<Table>)| {
                    let value = host.call(lua, &name, args).map_err(mlua::Error::external)?;
                    json_to_lua(lua, &value)
                })?;
            let search = pattern_search(&lua, Rc::clone(&budget))?;
            let settle = lua.create_function(|_, ()| Ok(()))?;
            let charge_budget = Rc::clone(&budget);
            let charge = lua.create_function(move |_, n: u64| {
                charge_budget.charge(n).map_err(mlua::Error::external)
            })?;
            let (metatables, no_op) = lua
                .load(PRELUDE)
                .set_name("=prelude")
                .call((cmd, search, settle, charge))?;

            let hook = Hook {
                budget,
                metatables,
                close_key: lua.create_string("__close")?,
                no_op,

                memory_limit: limits.max_memory_bytes.max(1),
            };
            lua.set_memory_limit(hook.memory_limit)?;
            hook.install(&lua, limits.max_instructions)?;
            lua.load(source)
                .set_name("=script")
                .set_mode(ChunkMode::Text)
                .call::<LuaValue>(())
        })
        .map_err(|e| to_hb_error(&e))?;
    lua_to_json(&lua, &value, &mut host.json).map(|json| json.to_string())
}

struct Hook {
    budget: Rc<Budget>,

    metatables: Table,
    close_key: mlua::String,
    no_op: Function,
    memory_limit: usize,
}

impl Hook {
    fn install(self, lua: &Lua, max_instructions: u64) -> mlua::Result<()> {
        let interval = u32::try_from(max_instructions)
            .unwrap_or(HOOK_INTERVAL)
            .clamp(1, HOOK_INTERVAL);
        let triggers = HookTriggers::new().every_nth_instruction(interval);
        lua.set_global_hook(triggers, move |lua, _| {
            let Err(error) = self.budget.charge(u64::from(interval)) else {
                return Ok(VmState::Continue);
            };
            self.disarm_close_handlers(lua)?;

            let fatal = error.clone();
            let every = HookTriggers::new().every_nth_instruction(1);
            lua.set_global_hook(every, move |_, _| Err(mlua::Error::external(fatal.clone())))?;
            Err(mlua::Error::external(error))
        })
    }

    fn disarm_close_handlers(&self, lua: &Lua) -> mlua::Result<()> {
        lua.set_memory_limit(0)?;
        let disarmed = self.metatables.for_each(|metatable: Table, _: bool| {
            if metatable.raw_get::<LuaValue>(&self.close_key)?.is_nil() {
                return Ok(());
            }
            metatable.raw_set(&self.close_key, &self.no_op)
        });
        lua.set_memory_limit(self.memory_limit)?;
        disarmed
    }
}

struct Host<'a> {
    limits: &'a ScriptLimits,
    executor: &'a mut dyn ScriptExecutor,
    budget: Rc<Budget>,
    json: JsonBudget,
    trace: Vec<TraceEntry>,
}

impl Host<'_> {
    fn call(
        &mut self,
        lua: &Lua,
        name: &mlua::String,
        args: Option<Table>,
    ) -> Result<serde_json::Value, VantaError> {
        if self.trace.len() >= self.limits.max_tool_calls {
            return Err(VantaError::new(
                ErrorCode::LimitExceeded,
                format!(
                    "script exceeded its limit of {} tool calls",
                    self.limits.max_tool_calls
                ),
            ));
        }
        let name = self.json.text(name)?;
        let (args_json, accepted) = match self.arguments(lua, args) {
            Ok(args_json) => (args_json, self.authorize(&name)),
            Err(error) => ("null".to_owned(), Err(error)),
        };
        let started = Instant::now();
        let outcome = dispatch(&mut self.trace, self.executor, &name, args_json, accepted);
        self.budget.exclude(started.elapsed());
        outcome
    }

    fn arguments(&mut self, lua: &Lua, args: Option<Table>) -> Result<String, VantaError> {
        let Some(args) = args else {
            return Ok("{}".to_owned());
        };
        match lua_to_json(lua, &LuaValue::Table(args), &mut self.json)? {
            object @ serde_json::Value::Object(_) => Ok(object.to_string()),
            _ => Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "command arguments must be a table of named fields",
            )),
        }
    }

    fn authorize(&self, name: &str) -> Result<(), VantaError> {
        if self.limits.authorize(name)?.expose_lua {
            Ok(())
        } else {
            Err(VantaError::new(
                ErrorCode::PolicyDenied,
                format!("command '{name}' is not available to Lua scripts"),
            ))
        }
    }
}

type SearchArgs = (mlua::String, mlua::String, usize, Option<usize>, bool, bool);

fn pattern_search(lua: &Lua, budget: Rc<Budget>) -> mlua::Result<Function> {
    lua.create_function(
        move |lua, (subject, pattern, init, last_end, anchored, plain): SearchArgs| {
            let subject = subject.as_bytes();
            let options = Search {
                init,
                last_end,
                anchored,
                plain,
            };
            let available = budget.remaining().saturating_mul(STEPS_PER_INSTRUCTION);
            let mut left = available;
            let result = search(&subject, &pattern.as_bytes(), options, &mut left);
            let spent = (available - left) / STEPS_PER_INSTRUCTION;
            budget.charge(spent).map_err(mlua::Error::external)?;

            let found = match result {
                Ok(Some(found)) => found,
                Ok(None) => return Ok(MultiValue::new()),
                Err(error @ PatternError::OutOfSteps) => {
                    let error = VantaError::new(ErrorCode::Timeout, error.to_string());
                    return Err(mlua::Error::external(error));
                }
                Err(error) => return Err(mlua::Error::runtime(error)),
            };
            let mut values = vec![found.start.into_lua(lua)?, found.end.into_lua(lua)?];
            for capture in found.captures {
                values.push(match capture {
                    Capture::Closed { start, end } => {
                        LuaValue::String(lua.create_string(&subject[start..end])?)
                    }
                    Capture::Open { start } | Capture::Position { start } => {
                        (start + 1).into_lua(lua)?
                    }
                });
            }
            Ok(MultiValue::from_vec(values))
        },
    )
}

fn to_hb_error(error: &mlua::Error) -> VantaError {
    if let Some(error) = error.downcast_ref::<VantaError>() {
        return error.clone();
    }
    match error {
        mlua::Error::CallbackError { cause, .. } | mlua::Error::WithContext { cause, .. } => {
            to_hb_error(cause)
        }
        mlua::Error::MemoryError(_) => {
            VantaError::new(ErrorCode::LimitExceeded, "script exceeded its memory limit")
        }

        other => VantaError::new(ErrorCode::InvalidArgument, other.to_string()),
    }
}
