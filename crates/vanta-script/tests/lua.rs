mod common;

use common::Recorder;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use vanta_proto::{CommandResponse, ErrorCode};
use vanta_script::{
    ScriptExecutor, ScriptLimits, ScriptResult, TraceEntry, run_script, trace_to_jsonl,
};

fn run(source: &str) -> ScriptResult {
    run_script(source, &ScriptLimits::default(), &mut Recorder::default())
}

fn value(source: &str) -> Value {
    let result = run(source);
    assert!(result.ok, "{source}\n{:?}", result.error);
    serde_json::from_str(&result.value_json).unwrap()
}

fn error_code(result: &ScriptResult) -> ErrorCode {
    assert!(!result.ok);
    assert_eq!(result.value_json, "null");
    result.error.as_ref().unwrap().code
}

#[test]
fn unsafe_globals_are_absent() {
    for name in [
        "os",
        "io",
        "package",
        "require",
        "debug",
        "coroutine",
        "dofile",
        "loadfile",
        "load",
        "collectgarbage",
        "print",
        "warn",
        "string.dump",
    ] {
        assert_eq!(
            value(&format!("return {name} == nil")),
            json!(true),
            "{name}"
        );
    }
    for call in [
        "os.execute('id')",
        "io.open('/etc/passwd')",
        "require('os')",
        "debug.getinfo(1)",
    ] {
        assert_eq!(error_code(&run(call)), ErrorCode::InvalidArgument, "{call}");
    }
}

#[test]
fn bytecode_is_rejected() {
    assert_eq!(error_code(&run("\u{1b}Lua")), ErrorCode::InvalidArgument);
}

#[test]
fn runaway_scripts_hit_the_instruction_budget() {
    let limits = ScriptLimits {
        max_instructions: 200_000,
        ..Default::default()
    };
    for source in [
        "while true do end",
        "while true do pcall(function() while true do end end) end",
        "local function f() pcall(f) while true do pcall(f) end end f()",
        "local function spin() while true do end end xpcall(spin, spin)",
        "local mt = {}
         local function f() local x <close> = setmetatable({}, mt) while true do end end
         mt.__close = f f()",
        "local mt = {__close = function() while true do end end}
         local x <close> = setmetatable({}, mt) while true do end",
        "getmetatable('').__close = function() while true do end end
         for _ in pairs, {1}, nil, 'closing' do while true do end end",
        "local mt = {}
         local function f() local x <close> = setmetatable({}, mt) pcall(f) while true do end end
         mt.__close = f f()",
        "local t, n = {}, 0
         local function fill() while true do n = n + 1 t[n] = {} end end
         pcall(hb.click, '#missing') pcall(fill) pcall(fill)
         while true do pcall(function() while true do end end) end",
        "table.sort({3, 2, 1}, function() while true do end end)",
        "error(setmetatable({}, {__tostring = function() while true do end end}))",
        "pcall(function() while true do end end) return 'survived'",
    ] {
        let started = Instant::now();
        let result = run_script(source, &limits, &mut Recorder::default());
        assert_eq!(error_code(&result), ErrorCode::Timeout, "{source}");
        assert!(result.instructions_used >= 200_000, "{source}");
        assert!(started.elapsed() < Duration::from_secs(5), "{source}");
    }
}

#[test]
fn library_calls_cannot_loop_outside_the_budget() {
    let limits = ScriptLimits {
        max_instructions: 200_000,
        ..Default::default()
    };
    for source in [
        "return ('a'):rep(5000):find(('.-'):rep(20) .. 'b')",
        "return ('a'):rep(100000):find(('a'):rep(50000) .. 'b', 1, true)",
        "table.move({}, 1, 1 << 60, 2)",
        "table.insert(setmetatable({}, {__len = function() return 1 << 60 end}), 1, 0)",
        "table.remove(setmetatable({}, {__len = function() return 1 << 60 end}), 1)",
        "table.concat(setmetatable({}, {__index = getmetatable, __metatable = ''}), '', 1, 1 << 60)",
        "table.sort(setmetatable({}, {__len = function() return 1 << 30 end, __index = type, __newindex = type}))",
    ] {
        let started = Instant::now();
        let result = run_script(source, &limits, &mut Recorder::default());
        assert_eq!(error_code(&result), ErrorCode::Timeout, "{source}");
        assert!(started.elapsed() < Duration::from_secs(5), "{source}");
    }
    assert_eq!(value("return (''):rep(1 << 60)"), json!(""));
}

#[test]
fn string_rep_and_utf8_operations_hit_the_budget_quickly() {
    let limits = ScriptLimits {
        max_instructions: 200_000,
        ..Default::default()
    };
    for source in [
        "for _ = 1, 100000 do local _ = ('a'):rep(100000) end",
        "local s = ('a'):rep(100000) for _ = 1, 100000 do utf8.offset(s, 50000) end",
        "local s = ('a'):rep(100000) for _ = 1, 100000 do utf8.codes(s) end",
        "local s = ('a'):rep(100000) for _ = 1, 100000 do utf8.codepoint(s, 1, 100) end",
    ] {
        let started = Instant::now();
        let result = run_script(source, &limits, &mut Recorder::default());
        assert_eq!(error_code(&result), ErrorCode::Timeout, "{source}");
        assert!(started.elapsed() < Duration::from_secs(2), "{source}");
    }
}

#[test]
fn finalizers_are_rejected() {
    let result = run("setmetatable({}, {__gc = function() while true do end end})");
    assert_eq!(error_code(&result), ErrorCode::InvalidArgument);
}

#[test]
fn vm_time_limit_excludes_the_executor() {
    struct Slow;
    impl ScriptExecutor for Slow {
        fn execute(&mut self, _: &str, _: &str) -> CommandResponse {
            std::thread::sleep(Duration::from_millis(400));
            CommandResponse::ok("null", 400)
        }
    }
    let limits = ScriptLimits {
        max_instructions: u64::MAX,
        max_vm_time: Duration::from_millis(200),
        ..Default::default()
    };
    let slow = run_script(
        "hb.wait({ms = 400}) for i = 1, 5000 do end",
        &limits,
        &mut Slow,
    );
    assert!(slow.ok, "{:?}", slow.error);
    assert!(slow.trace[0].duration_ms >= 400);
    let spin = run_script("while true do end", &limits, &mut Slow);
    assert_eq!(error_code(&spin), ErrorCode::Timeout);
}

#[test]
fn memory_bombs_hit_the_memory_limit() {
    let limits = ScriptLimits {
        max_memory_bytes: 4 * 1024 * 1024,
        ..Default::default()
    };
    for source in [
        "local t = {} for i = 1, 1e9 do t[i] = {i} end",
        "local s = 'x' while true do s = s .. s end",
        "return ('x'):rep(1 << 30)",
        "return (('x'):rep(1000):gsub('x', ('y'):rep(100000)))",
    ] {
        let result = run_script(source, &limits, &mut Recorder::default());
        assert_eq!(error_code(&result), ErrorCode::LimitExceeded, "{source}");
    }
    for max_memory_bytes in [0, 1, 1024] {
        let limits = ScriptLimits {
            max_memory_bytes,
            ..Default::default()
        };
        let result = run_script("return {1}", &limits, &mut Recorder::default());
        assert_eq!(error_code(&result), ErrorCode::LimitExceeded);
    }
}

#[test]
fn values_leaving_lua_are_bounded() {
    let shared = "local t = {1} for _ = 1, 40 do t = {t, t} end ";
    let big = "local s, t = ('x'):rep(1 << 20), {} for i = 1, 1000 do t[i] = s end ";
    for source in [
        format!("{shared} return t"),
        format!("{shared} hb.snapshot({{t = t}})"),
        format!("{big} return t"),
        "return {[1 << 60] = 1}".to_owned(),
    ] {
        assert_eq!(
            error_code(&run(&source)),
            ErrorCode::LimitExceeded,
            "{source}"
        );
    }
    for source in [
        "local t = {} t[1] = t return t",
        "local t = {} for _ = 1, 100000 do t = {t} end return t",
        "return print or hb.open",
        "return 0/0",
        "return '\\xff'",
        "return {1, a = 2}",
        "return {[0] = 1}",
    ] {
        assert_eq!(
            error_code(&run(source)),
            ErrorCode::InvalidArgument,
            "{source}"
        );
    }
}

#[test]
fn denied_commands_never_reach_the_executor() {
    let limits = ScriptLimits::default().with_allowed_tools(["open", "batch", "run", "proc"]);
    for (source, code) in [
        ("hb.click('#a')", ErrorCode::PolicyDenied),
        ("hb.cmd('batch', {steps = {}})", ErrorCode::PolicyDenied),
        ("hb.cmd('run', {script = ''})", ErrorCode::PolicyDenied),
        ("hb.cmd('proc', {action = 'exec'})", ErrorCode::PolicyDenied),
        ("hb.cmd('plugin', {})", ErrorCode::NotFound),
        ("hb.cmd('open', {'positional'})", ErrorCode::InvalidArgument),
    ] {
        let mut executor = Recorder::default();
        let result = run_script(source, &limits, &mut executor);
        assert_eq!(error_code(&result), code, "{source}");
        assert!(executor.calls.is_empty(), "{source}");
        assert_eq!(result.trace.len(), 1);
        assert_eq!(result.trace[0].error, result.error);
    }
}

#[test]
fn tool_calls_are_capped_even_when_caught() {
    let limits = ScriptLimits {
        max_tool_calls: 3,
        ..Default::default()
    };
    let mut executor = Recorder::default();
    let result = run_script(
        "for _ = 1, 10 do hb.click('#a') end",
        &limits,
        &mut executor,
    );
    assert_eq!(error_code(&result), ErrorCode::LimitExceeded);
    let caught = run_script(
        "for _ = 1, 10 do pcall(hb.click, '#a') end",
        &limits,
        &mut executor,
    );
    assert!(caught.ok);
    assert_eq!((result.tool_calls_used, caught.tool_calls_used), (3, 3));
    assert_eq!(executor.calls.len(), 6);
}

#[test]
fn multi_step_workflow_succeeds_with_a_jsonl_trace() {
    let mut executor = Recorder::default();
    let result = run_script(
        r##"
        local page = hb.open("https://example.com")
        hb.snapshot({interactive = true, depth = 6 / 2})
        hb.fill("@e1", "hello")
        local clicked, err = pcall(hb.click, "#missing")
        hb.wait({ms = 5})
        local title = hb.get("title")
        local data = hb.eval("[1, null]")
        hb.snapshot()
        return {status = page.status, clicked = clicked, message = tostring(err):match("no element"),
                word = title:match("^%a+"), data = data, hole = data[2] == nil}
        "##,
        &ScriptLimits::default(),
        &mut executor,
    );
    assert!(result.ok, "{:?}", result.error);
    assert_eq!(
        serde_json::from_str::<Value>(&result.value_json).unwrap(),
        json!({"status": 200, "clicked": false, "message": "no element", "word": "Example",
               "data": [1, null, {"empty": []}], "hole": true})
    );
    assert_eq!(
        executor.calls,
        [
            ("open", json!({"url": "https://example.com"})),
            ("snapshot", json!({"interactive": true, "depth": 3})),
            ("fill", json!({"target": "@e1", "value": "hello"})),
            ("click", json!({"target": "#missing"})),
            ("wait", json!({"ms": 5})),
            ("get", json!({"kind": "title"})),
            ("eval", json!({"script": "[1, null]"})),
            ("snapshot", json!({})),
        ]
        .map(|(name, args)| (name.to_owned(), args))
    );
    let jsonl = trace_to_jsonl(&result.trace);
    let parsed: Vec<TraceEntry> = jsonl
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(parsed, result.trace);
    assert_eq!(result.tool_calls_used, 8);
    assert!(parsed.iter().enumerate().all(|(i, e)| e.step == i));
    assert_eq!(parsed[3].error.as_ref().unwrap().code, ErrorCode::NotFound);
}

#[test]
fn failures_keep_their_type() {
    assert_eq!(
        error_code(&run("hb.click('#missing')")),
        ErrorCode::NotFound
    );
    assert_eq!(error_code(&run("hb.cmd('read')")), ErrorCode::Internal);
    assert_eq!(error_code(&run("return +")), ErrorCode::InvalidArgument);
    let thrown = run("error('boom')");
    assert!(thrown.error.unwrap().message.contains("script:1: boom"));
}

#[test]
#[should_panic(expected = "executor bug")]
fn executor_panics_are_not_swallowed_by_pcall() {
    struct Broken;
    impl ScriptExecutor for Broken {
        fn execute(&mut self, _: &str, _: &str) -> CommandResponse {
            panic!("executor bug")
        }
    }
    run_script(
        "pcall(hb.click, '#a')",
        &ScriptLimits::default(),
        &mut Broken,
    );
}

fn assert_same_as_stock_lua(source: &str) {
    let stock: String = mlua::Lua::new().load(source).call(()).unwrap();
    let limits = ScriptLimits {
        max_instructions: 200_000_000,
        ..Default::default()
    };
    let ours = run_script(source, &limits, &mut Recorder::default());
    assert!(ours.ok, "{:?}", ours.error);
    let ours: String = serde_json::from_str(&ours.value_json).unwrap();
    for (ours, stock) in ours.lines().zip(stock.lines()) {
        assert_eq!(ours, stock);
    }
    assert_eq!(ours.len(), stock.len());
}

const LOG: &str = r#"
    local out = {}
    -- Error text differs from stock Lua, so failures compare only as failures.
    local function log(label, ok, ...)
      local r = table.pack(...)
      for i = 1, r.n do
        r[i] = type(r[i]) == "string" and string.format("%q", r[i]):gsub("\n", "n") or tostring(r[i])
      end
      out[#out + 1] = label .. " => " .. (ok and table.concat(r, ",") or "error")
    end
"#;

#[test]
fn replaced_library_functions_match_stock_lua() {
    assert_same_as_stock_lua(&format!(
        r#"{LOG}
        local function try(label, f, ...) log(label, pcall(f, ...)) end
        for _, c in ipairs({{
          {{"  trim me ", "^%s*(.-)%s*$"}}, {{"key = value", "(%w+)%s*=%s*(%w+)"}}, {{"f(a(b)c)d", "%b()"}},
          {{"THE (quick) fox", "%f[%a]%a+"}}, {{"abcabc", "(abc)%1"}}, {{"hello", "()ll()"}}, {{"a]b-c", "[]%-]"}},
          {{"x^y", "x^y"}}, {{"a.b", "%."}}, {{"", ""}}, {{"abc", ""}}, {{"a\0b", "%z?\0"}}, {{"abc", "[^a]+$"}},
          {{"abc", "("}}, {{"abc", ")"}}, {{"abc", "%"}}, {{"abc", "[a"}}, {{"abc", "%1"}}, {{"abc", "%f"}},
          {{"abc", "%b"}}, {{"abc", "[%"}}, {{"x5", "[%a-z]%d"}}, {{"0x1F", "^0[xX](%x+)$"}}, {{12345, 34}},
        }}) do
          local s, p = c[1], c[2]
          try(p, string.find, s, p) try(p, string.match, s, p) try(p, string.gsub, s, p, "<%1>")
          try(p, string.gsub, s, p, "%1", 1) try(p, string.gsub, s, p, {{abc = "T"}})
          try(p, string.gsub, s, p, function(a) return a == "" and "E" or nil end)
          for _, init in ipairs({{-100, -2, 0, 2, 100}}) do
            try(p .. init, string.find, s, p, init) try(p .. init, string.match, s, p, init)
            try(p .. init, string.find, s, p, init, true)
          end
          try(p, function() local r = {{}} for a, b in string.gmatch(s, p) do r[#r + 1] = tostring(a) .. tostring(b) end
            return table.concat(r, "|") end)
        end
        try("bad repl", string.gsub, "a", "a", "%2") try("bad repl", string.gsub, "a", "a", "%x")
        try("bad repl", string.gsub, "a", "a", true) try("table repl", string.gsub, "a", "a", function() return {{}} end)
        try("%%", string.gsub, "a", "a", "%%") try("%0", string.gsub, "abc", "(b)", "<%0%1>") try("num", string.gsub, "a", "a", 7)
        try("rep", string.rep, "ab", 3, "-") try("rep", string.rep, "", 3, "-") try("rep", string.rep, "a", -1)
        local function seq(f, ...) local t = {{1, 2, 3, 4, 5}} local r = f(t, ...) return r, table.concat(t, " ") end
        for pos = -1, 8 do
          try("insert" .. pos, seq, table.insert, pos, 9) try("remove" .. pos, seq, table.remove, pos)
          try("remove empty" .. pos, table.remove, {{}}, pos)
        end
        try("insert", seq, table.insert, 9) try("insert", seq, table.insert) try("remove", seq, table.remove)
        for target = 1, 6 do
          try("move" .. target, function() return table.concat(table.move({{1, 2, 3, 4, 5}}, 2, 4, target), " ") end)
          try("move to" .. target, function() return table.concat(table.move({{1, 2, 3}}, 1, 3, target, {{7, 7, 7, 7, 7}}), " ") end)
        end
        try("sort", function() local t = {{3, 1, 2}} table.sort(t) return table.concat(t, " ") end)
        try("sort", function() local t = {{3, 1, 2}} table.sort(t, function(a, b) return a > b end) return table.concat(t, " ") end)
        try("sort", table.sort, {{1, "a"}})
        try("concat", table.concat, {{1, 2.5, "x"}}, ", ", 2, 3) try("concat", table.concat, {{1, {{}}}}) try("concat", table.concat, {{}}, "", 1, 2)
        try("xpcall", xpcall, error, function(e) return "h" .. e end, "e") try("xpcall", xpcall, math.max, print, 1, 2)
        return table.concat(out, "\n")"#
    ));
}

#[test]
fn random_patterns_match_stock_lua() {
    assert_same_as_stock_lua(&format!(
        r#"{LOG}
        local seed = 12345
        local function rnd(n) seed = (seed * 1103515245 + 12345) & 0x7fffffff return (seed >> 8) % n + 1 end
        local atoms = {{"a", "b", ".", "%a", "%A", "%d", "[ab]", "[^a]", "[a-c]", "[%d_]", "%s", "(", ")", "()", "%b()",
          "%f[%a]", "%f[^b]", "%1", "$", "^", "-", "]", "[]a]", "%."}}
        local suffixes = {{"", "", "", "*", "+", "-", "?"}}
        local letters = {{"a", "b", "c", "1", " ", "(", ")", "_", ".", "^", "$"}}
        for _ = 1, 20000 do
          local p, s = "", ""
          for _ = 1, rnd(6) do p = p .. atoms[rnd(#atoms)] .. suffixes[rnd(#suffixes)] end
          for _ = 1, rnd(12) - 1 do s = s .. letters[rnd(#letters)] end
          local label = s .. " ~ " .. p
          log(label, pcall(string.find, s, p, rnd(4)))
          log(label, pcall(string.gsub, s, p, function(...) return table.concat({{...}}, "|") end))
        end
        return table.concat(out, "\n")"#
    ));
}
