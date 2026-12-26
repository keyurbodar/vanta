mod common;

use common::Recorder;
use serde_json::{Value, json};
use vanta_proto::ErrorCode;
use vanta_script::{
    BatchResult, ScriptLimits, TraceEntry, parse_batch_plan, run_batch, trace_to_jsonl,
};

fn run(plan: Value, limits: &ScriptLimits) -> (BatchResult, Recorder) {
    let plan = parse_batch_plan(&plan.to_string()).unwrap();
    let mut executor = Recorder::default();
    let result = run_batch(&plan, limits, &mut executor);
    (result, executor)
}

#[test]
fn substitutes_outputs_and_traces_every_step() {
    let (result, executor) = run(
        json!([
            {"command": "open", "args": {"url": "https://example.com"}, "save_as": "page"},
            {"command": "get", "args": {"kind": "title"}, "save_as": "title"},
            {"command": "fill", "args": {"target": "#q", "value": "[{{ prev }}] {{vars.page}} {{other}} {{{vars.title}}}"}},
            {"command": "wait", "args": {"page": "{{vars.page}}", "list": ["{{vars.title}}", 1]}},
        ]),
        &ScriptLimits::default(),
    );
    assert!(result.ok, "{:?}", result.error);
    let page = json!({"url": "https://example.com", "status": 200});

    let title = "Example {{vars.secret}}";
    assert_eq!(
        executor.calls[2].1["value"],
        json!(format!("[{title}] {page} {{{{other}}}} {{{title}}}"))
    );
    assert_eq!(
        executor.calls[3].1,
        json!({"page": page, "list": [title, 1]})
    );
    assert_eq!(result.results[0], page);

    let parsed: Vec<TraceEntry> = trace_to_jsonl(&result.trace)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(parsed, result.trace);
    assert_eq!((parsed.len(), result.tool_calls_used), (4, 4));
    let traced: Value = serde_json::from_str(&parsed[3].args_json).unwrap();
    assert_eq!(traced, executor.calls[3].1);
}

#[test]
fn invalid_plans_execute_nothing() {
    let limits = ScriptLimits {
        max_tool_calls: 3,
        ..ScriptLimits::default().with_allowed_tools(["open", "click", "batch", "run"])
    };
    let open = json!({"command": "open", "args": {"url": "https://example.com"}});
    for (bad, code) in [
        (json!({"command": "nope"}), ErrorCode::NotFound),
        (json!({"command": "fill"}), ErrorCode::PolicyDenied),
        (json!({"command": "batch"}), ErrorCode::PolicyDenied),
        (json!({"command": "run"}), ErrorCode::PolicyDenied),
        (
            json!({"command": "click", "args": {"target": ["{{vars.x}}"]}}),
            ErrorCode::InvalidArgument,
        ),
        (
            json!({"command": "click", "save_as": "a b"}),
            ErrorCode::InvalidArgument,
        ),
        (
            json!({"command": "click", "args": {"target": "{{vars.x}}"}, "save_as": "x"}),
            ErrorCode::InvalidArgument,
        ),
    ] {
        let (result, executor) = run(json!([open, bad]), &limits);
        let error = result.error.unwrap();
        assert_eq!(error.code, code, "{bad}");
        assert!(error.message.starts_with("step 1: "), "{}", error.message);
        assert!(!result.ok && executor.calls.is_empty() && result.trace.is_empty());
    }
    for (plan, code) in [
        (json!([]), ErrorCode::InvalidArgument),
        (json!([open, open, open, open]), ErrorCode::LimitExceeded),
        (
            json!([{"command": "open", "args": {"url": "{{prev}}"}}]),
            ErrorCode::InvalidArgument,
        ),
    ] {
        let (result, executor) = run(plan, &limits);
        assert_eq!(result.error.unwrap().code, code);
        assert!(executor.calls.is_empty());
    }
}

#[test]
fn malformed_json_is_rejected() {
    for plan in [
        "{}",
        "[",
        r#"[{"args": {}}]"#,
        r#"[{"command": "open", "args": []}]"#,
        r#"[{"command": "open", "saveAs": "x"}]"#,
    ] {
        assert_eq!(
            parse_batch_plan(plan).unwrap_err().code,
            ErrorCode::InvalidArgument
        );
    }
}

#[test]
fn failures_stop_the_batch_unless_tolerated() {
    let failing = json!({"command": "click", "args": {"target": "#missing"}, "save_as": "clicked"});
    let (result, executor) = run(
        json!([failing, {"command": "reload"}]),
        &ScriptLimits::default(),
    );
    assert_eq!(result.error.unwrap().code, ErrorCode::NotFound);
    assert_eq!((executor.calls.len(), result.trace.len()), (1, 1));

    let mut tolerated = failing;
    tolerated["continue_on_error"] = json!(true);
    let (result, executor) = run(
        json!([tolerated, {"command": "reload"}]),
        &ScriptLimits::default(),
    );
    assert!(result.ok && !result.trace[0].ok && result.trace[1].ok);
    assert_eq!(executor.calls.len(), 2);

    for reference in ["{{prev}}", "{{vars.clicked}}"] {
        let (result, executor) = run(
            json!([tolerated, {"command": "fill", "args": {"target": "#q", "value": reference}}]),
            &ScriptLimits::default(),
        );
        assert_eq!(result.error.unwrap().code, ErrorCode::NotFound);
        assert_eq!((executor.calls.len(), result.trace.len()), (1, 2));
    }
}

#[test]
fn repeated_substitution_cannot_exhaust_memory() {
    let double = json!({"command": "fill", "args": {"value": "{{prev}}{{prev}}"}});
    let mut steps = vec![json!({"command": "get"})];
    steps.extend(std::iter::repeat_n(double, 90));
    let limits = ScriptLimits {
        max_memory_bytes: 1 << 20,
        ..Default::default()
    };
    let (result, _) = run(json!(steps), &limits);
    assert_eq!(result.error.unwrap().code, ErrorCode::LimitExceeded);
}
