use clap::{CommandFactory, Parser};
use serde_json::Value;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use vanta::{Cli, DoctorReport, run_cli_from};
use vanta_flow_core::{FLOW_SPEC_VERSION, FlowSpec, FlowStep};
use vanta_proto::{
    ControlMode, EngineKind, ErrorCode, ProfileMode, RenderMode, SessionConfig, SessionState,
};
use vanta_store::{HbStore, SessionRecord};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_store_path(label: &str) -> PathBuf {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    std::env::temp_dir().join(format!("hb-cli-test-{pid}-{n}-{label}.db"))
}

fn hb_bin() -> &'static str {
    env!("CARGO_BIN_EXE_vanta")
}

async fn spawn_http_server(status_line: &'static str, body: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local tcp listener");
    let addr = listener.local_addr().expect("local addr");

    tokio::spawn(async move {
        if let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(resp.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });

    format!("http://{addr}")
}

#[derive(Debug, Clone)]
struct CapturedRequest {
    request_line: String,
    headers: String,
    body: String,
}

async fn spawn_capturing_http_server(
    status_line: &'static str,
    body: &'static str,
) -> (String, Arc<Mutex<Option<CapturedRequest>>>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local tcp listener");
    let addr = listener.local_addr().expect("local addr");
    let captured = Arc::new(Mutex::new(None));
    let captured_clone = Arc::clone(&captured);

    tokio::spawn(async move {
        if let Ok((mut socket, _)) = listener.accept().await {
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];

            while let Ok(n) = socket.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&raw);
                if let Some((head, tail)) = text.split_once("\r\n\r\n") {
                    let content_len = head
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if tail.len() >= content_len {
                        break;
                    }
                }
            }
            let text = String::from_utf8_lossy(&raw).into_owned();
            let (head, body_str) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
            let request_line = head.lines().next().unwrap_or_default().to_owned();
            *captured_clone.lock().unwrap() = Some(CapturedRequest {
                request_line,
                headers: head.to_owned(),
                body: body_str.to_owned(),
            });
            let resp = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(resp.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });

    (format!("http://{addr}"), captured)
}

#[test]
fn clap_definition_passes_debug_assert_with_no_flag_collisions() {
    Cli::command().debug_assert();
}

#[test]
fn default_engine_is_chrome_and_blood_browser_is_opt_in() {
    let default_cli = Cli::try_parse_from(["hb", "doctor"]).expect("parse default cli");
    assert_eq!(default_cli.engine, None);
    let resolved = vanta_engines::resolve_engine(default_cli.engine.as_deref(), None)
        .expect("resolve default engine");
    assert_eq!(resolved, EngineKind::Chrome);
    assert_ne!(resolved, EngineKind::BloodBrowser);

    let bb_cli =
        Cli::try_parse_from(["hb", "--engine", "blood-browser", "doctor"]).expect("parse bb cli");
    assert_eq!(bb_cli.engine.as_deref(), Some("blood-browser"));
    let resolved_bb = vanta_engines::resolve_engine(bb_cli.engine.as_deref(), None)
        .expect("resolve blood-browser");
    assert_eq!(resolved_bb, EngineKind::BloodBrowser);
}

#[test]
fn plugin_subcommand_is_rejected() {
    let parsed = Cli::try_parse_from(["hb", "plugin"]);
    assert!(
        parsed.is_err(),
        "`hb plugin` must be rejected by CLI parser"
    );

    let output = Command::new(hb_bin())
        .arg("plugin")
        .output()
        .expect("run hb plugin");
    assert!(
        !output.status.success(),
        "`hb plugin` binary invocation must exit non-zero"
    );
}

#[tokio::test]
async fn commands_json_lists_50_plus_canonical_commands_with_no_plugin() {
    let out = run_cli_from(["hb", "commands", "--json"])
        .await
        .expect("hb commands --json");
    assert_eq!(out.exit_code, 0);

    let commands: Vec<Value> = serde_json::from_str(&out.stdout).expect("valid JSON array");
    assert!(
        commands.len() >= 50,
        "expected >= 50 canonical commands, got {}",
        commands.len()
    );
    assert!(
        !commands
            .iter()
            .any(|c| c.get("name").and_then(Value::as_str) == Some("plugin")),
        "canonical commands must never expose `plugin`"
    );

    let filtered = run_cli_from(["hb", "commands", "--group", "workflows-flows", "--json"])
        .await
        .expect("hb commands --group");
    let wf_cmds: Vec<Value> = serde_json::from_str(&filtered.stdout).expect("valid filtered JSON");
    assert!(!wf_cmds.is_empty());
    assert!(
        wf_cmds
            .iter()
            .all(|c| c.get("group").and_then(Value::as_str) == Some("workflows-flows"))
    );
}

#[tokio::test]
async fn doctor_json_reports_all_five_engines_cleanly() {
    let out = run_cli_from(["hb", "doctor", "--json"])
        .await
        .expect("hb doctor --json");
    assert_eq!(out.exit_code, 0);

    let report: DoctorReport = serde_json::from_str(&out.stdout).expect("parse DoctorReport");
    assert_eq!(report.default_engine, EngineKind::Chrome);
    assert_eq!(report.engines.len(), 5);

    let names: Vec<EngineKind> = report.engines.iter().map(|e| e.engine).collect();
    assert_eq!(
        names,
        vec![
            EngineKind::Chrome,
            EngineKind::BloodBrowser,
            EngineKind::Firefox,
            EngineKind::Lightpanda,
            EngineKind::Obscura,
        ]
    );
    assert!(report.engines[0].is_default);
    assert!(!report.engines[1].is_default);
}

#[tokio::test]
async fn run_inline_lua_math_budget_and_trace_jsonl() {
    let math_out = run_cli_from(["hb", "run", "--inline", "return 2 + 2"])
        .await
        .expect("hb run math");
    assert_eq!(math_out.exit_code, 0);
    assert_eq!(math_out.stdout.trim(), "4");

    let ctl_url = spawn_http_server(
        "200 OK",
        r#"{"ok":true,"data_json":"{\"command\":\"snapshot\"}","error":null,"duration_ms":1}"#,
    )
    .await;
    let traced_out = run_cli_from([
        "hb",
        "--ctl",
        &ctl_url,
        "--session",
        "sid-lua",
        "run",
        "--inline",
        "local s = hb.snapshot({}); return s.command",
        "--trace",
    ])
    .await
    .expect("hb run traced");
    assert_eq!(traced_out.exit_code, 0, "stderr: {}", traced_out.stderr);
    assert_eq!(traced_out.stdout.trim(), "\"snapshot\"");
    let trace_lines: Vec<&str> = traced_out.stderr.lines().collect();
    assert_eq!(trace_lines.len(), 1, "expected 1 JSONL trace entry");
    let entry: Value = serde_json::from_str(trace_lines[0]).expect("valid JSONL trace entry");
    assert_eq!(entry.get("tool").and_then(Value::as_str), Some("snapshot"));
    assert_eq!(entry.get("ok").and_then(Value::as_bool), Some(true));

    let loop_out = run_cli_from([
        "hb",
        "run",
        "--inline",
        "while true do end",
        "--max-instructions",
        "5000",
        "--json",
    ])
    .await
    .expect("hb run infinite loop");
    assert_ne!(loop_out.exit_code, 0);
    let result: Value = serde_json::from_str(&loop_out.stdout).expect("valid ScriptResult JSON");
    assert_eq!(result.get("ok").and_then(Value::as_bool), Some(false));
    assert_eq!(
        result
            .get("error")
            .and_then(|e| e.get("code"))
            .and_then(Value::as_str),
        Some("timeout")
    );
}

#[tokio::test]
async fn batch_inline_executes_end_to_end_with_trace() {
    let store_path = temp_store_path("batch-trace");
    let store_str = store_path.display().to_string();
    let out = run_cli_from([
        "hb",
        "--store",
        &store_str,
        "batch",
        "--inline",
        r#"[{"command":"session","args":{"action":"list"}}]"#,
        "--trace",
        "--json",
    ])
    .await
    .expect("hb batch inline");
    let _ = std::fs::remove_file(&store_path);
    assert_eq!(out.exit_code, 0);

    let batch: Value = serde_json::from_str(&out.stdout).expect("valid BatchResult JSON");
    assert_eq!(batch.get("ok").and_then(Value::as_bool), Some(true));
    assert_eq!(
        batch.get("tool_calls_used").and_then(Value::as_u64),
        Some(1)
    );

    let trace_lines: Vec<&str> = out.stderr.lines().collect();
    assert_eq!(trace_lines.len(), 1);
    let entry: Value = serde_json::from_str(trace_lines[0]).expect("valid batch JSONL trace");
    assert_eq!(entry.get("tool").and_then(Value::as_str), Some("session"));
    assert_eq!(entry.get("ok").and_then(Value::as_bool), Some(true));
}

#[tokio::test]
async fn vps_init_script_generates_valid_bootstrap_and_rejects_injection() {
    let ok_out = run_cli_from([
        "hb",
        "vps",
        "init-script",
        "--name",
        "eu-node-1",
        "--zone",
        "eu-central",
        "--ctl",
        "ctl.example.com:7443",
        "--json",
    ])
    .await
    .expect("hb vps init-script");
    assert_eq!(ok_out.exit_code, 0);

    let payload: Value = serde_json::from_str(&ok_out.stdout).expect("valid JSON");
    let script = payload
        .get("script")
        .and_then(Value::as_str)
        .expect("script field");
    let unit = payload
        .get("systemd_unit")
        .and_then(Value::as_str)
        .expect("systemd_unit field");
    assert!(script.contains("#!/usr/bin/env bash"));
    assert!(script.contains("eu-node-1"));
    assert!(unit.contains("ExecStart=/usr/local/bin/vanta-node serve"));

    let injected = run_cli_from([
        "hb",
        "vps",
        "init-script",
        "--name",
        "eu-1; rm -rf /",
        "--zone",
        "eu-central",
        "--ctl",
        "ctl.example.com:7443",
    ])
    .await;
    let err = injected.expect_err("must reject shell injection in node name");
    assert_eq!(err.code, ErrorCode::InvalidArgument);

    let injected_ctl = run_cli_from([
        "hb",
        "vps",
        "init-script",
        "--name",
        "eu-1",
        "--zone",
        "eu-central",
        "--ctl",
        "ctl.example.com:7443$(id)",
    ])
    .await;
    let err_ctl = injected_ctl.expect_err("must reject shell injection in ctl endpoint");
    assert_eq!(err_ctl.code, ErrorCode::InvalidArgument);
}

#[tokio::test]
async fn vps_add_list_remove_persists_in_local_store() {
    let store_path = temp_store_path("vps");
    let store_str = store_path.display().to_string();

    let add_out = run_cli_from([
        "hb",
        "--store",
        &store_str,
        "vps",
        "add",
        "--id",
        "us-east-1",
        "--zone",
        "us-east",
        "--endpoint",
        "203.0.113.10:7443",
        "--supported-engine",
        "chrome",
        "--supported-engine",
        "blood-browser",
        "--json",
    ])
    .await
    .expect("vps add");
    assert_eq!(add_out.exit_code, 0);

    let list_out = run_cli_from(["hb", "--store", &store_str, "vps", "list", "--json"])
        .await
        .expect("vps list");
    let nodes: Vec<Value> = serde_json::from_str(&list_out.stdout).expect("nodes JSON");
    assert_eq!(nodes.len(), 1);
    assert_eq!(
        nodes[0].get("id").and_then(Value::as_str),
        Some("us-east-1")
    );

    let rm_out = run_cli_from([
        "hb",
        "--store",
        &store_str,
        "vps",
        "remove",
        "us-east-1",
        "--json",
    ])
    .await
    .expect("vps remove");
    assert_eq!(rm_out.exit_code, 0);

    let _ = std::fs::remove_file(&store_path);
}

#[tokio::test]
async fn fetch_blocks_loopback_by_default_and_succeeds_with_allow_private() {
    let url = spawn_http_server("200 OK", "hello-tier0").await;

    let blocked = run_cli_from(["hb", "fetch", &url]).await;
    let err = blocked.expect_err("127.0.0.1 must be blocked by default SSRF policy");
    assert_eq!(err.code, ErrorCode::SsrfBlocked);

    let allowed = run_cli_from(["hb", "fetch", &url, "--allow-private", "--json"])
        .await
        .expect("fetch with --allow-private");
    assert_eq!(allowed.exit_code, 0);

    let resp: Value = serde_json::from_str(&allowed.stdout).expect("FetchResponse JSON");
    assert_eq!(resp.get("status").and_then(Value::as_u64), Some(200));
    assert_eq!(
        resp.get("body").and_then(Value::as_str),
        Some("hello-tier0")
    );
}

#[tokio::test]
async fn flow_list_show_replay_escalation_and_delete() {
    let store_path = temp_store_path("flow");
    let store_str = store_path.display().to_string();
    let url = spawn_http_server("401 Unauthorized", "login required").await;

    let store = HbStore::open(&store_path).expect("open store");
    let spec = FlowSpec {
        version: FLOW_SPEC_VERSION,
        name: "auth-check".to_owned(),
        description: Some("test flow".to_owned()),
        origin: Some(url.clone()),
        params: Vec::new(),
        steps: vec![FlowStep {
            id: "step-0".to_owned(),
            method: "GET".to_owned(),
            url_template: url,
            headers: Vec::new(),
            body_template: None,
            content_type: None,
            expected_status: Some(200),
        }],
        stripped_telemetry_count: 0,
        redacted_credential_count: 0,
    };
    store.save_flow(&spec).expect("save flow");
    drop(store);

    let list_out = run_cli_from(["hb", "--store", &store_str, "flow", "list", "--json"])
        .await
        .expect("flow list");
    let flows: Vec<Value> = serde_json::from_str(&list_out.stdout).expect("flows JSON");
    assert_eq!(flows.len(), 1);

    let show_out = run_cli_from(["hb", "--store", &store_str, "flow", "show", "auth-check"])
        .await
        .expect("flow show");
    assert!(show_out.stdout.contains("\"auth-check\""));

    let replay_out = run_cli_from([
        "hb",
        "--store",
        &store_str,
        "flow",
        "replay",
        "auth-check",
        "--allow-private",
    ])
    .await
    .expect("flow replay");
    assert_eq!(replay_out.exit_code, 0);
    assert!(
        replay_out.stdout.contains("ESCALATION REQUIRED"),
        "expected escalation message, got: {}",
        replay_out.stdout
    );

    let del_out = run_cli_from(["hb", "--store", &store_str, "flow", "delete", "auth-check"])
        .await
        .expect("flow delete");
    assert_eq!(del_out.exit_code, 0);

    let _ = std::fs::remove_file(&store_path);
}

#[tokio::test]
async fn local_browser_commands_return_not_ready_and_remote_ctl_sends_auth_and_exact_routes() {
    for argv in [
        vec!["hb", "snapshot", "-i", "--json"],
        vec!["hb", "open", "https://example.com", "--json"],
        vec!["hb", "click", "@e1", "--json"],
        vec!["hb", "fill", "@e2", "hello", "--json"],
        vec![
            "hb",
            "exec",
            "eval",
            "--args-json",
            r#"{"expr":"1+1"}"#,
            "--json",
        ],
    ] {
        let out = run_cli_from(argv.clone())
            .await
            .expect("run local browser cmd");
        assert_ne!(out.exit_code, 0, "local {argv:?} must fail with NotReady");
        let resp: Value = serde_json::from_str(&out.stdout).expect("CommandResponse JSON");
        assert_eq!(resp.get("ok").and_then(Value::as_bool), Some(false));
        assert_eq!(
            resp.get("error")
                .and_then(|e| e.get("code"))
                .and_then(Value::as_str),
            Some("not_ready"),
            "expected not_ready for {argv:?}, got {resp}"
        );
    }

    let store_path = temp_store_path("sessions");
    let store_str = store_path.display().to_string();
    {
        let store = HbStore::open(&store_path).expect("open store");
        store
            .upsert_session(&SessionRecord {
                id: "s_local_1".to_owned(),
                engine: EngineKind::Chrome,
                render_mode: RenderMode::Headless,
                state: SessionState::Active,
                node_id: "local".to_owned(),
                profile_name: None,
                profile_mode: ProfileMode::ReadWrite,
                fencing_token: 0,
                read_only: false,
                control_mode: ControlMode::AgentActive,
                created_at_ms: 1000,
                updated_at_ms: 1000,
                config: SessionConfig::default(),
            })
            .expect("upsert session");
    }
    let local_sessions = run_cli_from(["hb", "--store", &store_str, "session", "list", "--json"])
        .await
        .expect("local session list");
    assert_eq!(local_sessions.exit_code, 0);
    let sess_resp: Value = serde_json::from_str(&local_sessions.stdout).expect("session JSON");
    assert_eq!(sess_resp.get("ok").and_then(Value::as_bool), Some(true));
    let data: Value = serde_json::from_str(
        sess_resp
            .get("data_json")
            .and_then(Value::as_str)
            .expect("data_json"),
    )
    .expect("parse data_json");
    assert_eq!(
        data["sessions"][0]["id"].as_str(),
        Some("s_local_1"),
        "local session list must read from HbStore"
    );
    let _ = std::fs::remove_file(&store_path);

    let (ctl_url, cap) = spawn_capturing_http_server(
        "200 OK",
        r#"{"ok":true,"data_json":"{\"remote\":true}","error":null,"duration_ms":3}"#,
    )
    .await;
    let remote_out = run_cli_from([
        "hb",
        "--ctl",
        &ctl_url,
        "--api-token",
        "tok-secret-123",
        "--session",
        "sid-42",
        "exec",
        "open",
        "--args-json",
        r#"{"url":"https://example.com"}"#,
        "--json",
    ])
    .await
    .expect("remote exec");
    assert_eq!(remote_out.exit_code, 0);
    let resp: Value = serde_json::from_str(&remote_out.stdout).expect("remote response JSON");
    assert_eq!(resp.get("ok").and_then(Value::as_bool), Some(true));
    assert_eq!(
        resp.get("data_json").and_then(Value::as_str),
        Some(r#"{"remote":true}"#)
    );
    let req = cap.lock().unwrap().clone().expect("captured exec request");
    assert!(
        req.request_line
            .starts_with("POST /v1/sessions/sid-42/exec ")
    );
    assert!(
        req.headers
            .to_ascii_lowercase()
            .contains("authorization: bearer tok-secret-123"),
        "missing bearer token header: {}",
        req.headers
    );

    let (ctl_url, cap) = spawn_capturing_http_server("200 OK", r#"{"sessions":[]}"#).await;
    let list_out = run_cli_from([
        "hb",
        "--ctl",
        &ctl_url,
        "--api-token",
        "tok-list",
        "session",
        "list",
        "--json",
    ])
    .await
    .expect("remote session list");
    assert_eq!(list_out.exit_code, 0);
    let req = cap.lock().unwrap().clone().expect("captured session list");
    assert!(req.request_line.starts_with("GET /v1/sessions "));
    assert!(
        req.headers
            .to_ascii_lowercase()
            .contains("authorization: bearer tok-list")
    );

    let (ctl_url, cap) =
        spawn_capturing_http_server("201 Created", r#"{"session":{"id":"s_new"}}"#).await;
    let new_out = run_cli_from([
        "hb",
        "--ctl",
        &ctl_url,
        "--api-token",
        "tok-new",
        "session",
        "new",
        "--json",
    ])
    .await
    .expect("remote session new");
    assert_eq!(new_out.exit_code, 0);
    let req = cap.lock().unwrap().clone().expect("captured session new");
    assert!(req.request_line.starts_with("POST /v1/sessions "));
    assert!(
        req.headers
            .to_ascii_lowercase()
            .contains("authorization: bearer tok-new")
    );
    let body: Value = serde_json::from_str(&req.body).expect("session new JSON body");
    assert_eq!(body.get("engine").and_then(Value::as_str), Some("chrome"));
    assert!(
        body.get("session_id").is_none() && body.get("action").is_none(),
        "POST /v1/sessions must not send session_id or action: {body}"
    );

    let (ctl_url, cap) = spawn_capturing_http_server("200 OK", r#"{"id":"eu-1"}"#).await;
    let vps_out = run_cli_from([
        "hb",
        "--ctl",
        &ctl_url,
        "--api-token",
        "tok-vps",
        "vps",
        "add",
        "--id",
        "eu-1",
        "--zone",
        "eu-central",
        "--endpoint",
        "203.0.113.5:7443",
        "--supported-engine",
        "chrome",
        "--json",
    ])
    .await
    .expect("remote vps add");
    assert_eq!(vps_out.exit_code, 0);
    let req = cap.lock().unwrap().clone().expect("captured vps add");
    assert!(req.request_line.starts_with("POST /v1/nodes/register "));
    assert!(
        req.headers
            .to_ascii_lowercase()
            .contains("authorization: bearer tok-vps")
    );
    let body: Value = serde_json::from_str(&req.body).expect("vps add JSON body");
    assert_eq!(body.get("id").and_then(Value::as_str), Some("eu-1"));
    assert!(
        body.get("last_heartbeat_ms").is_none(),
        "RegisterNodeRequest rejects unknown field last_heartbeat_ms: {body}"
    );
}

async fn spawn_multi_capturing_http_server(
    responses: Vec<(&'static str, &'static str)>,
) -> (String, Arc<Mutex<Vec<CapturedRequest>>>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local tcp listener");
    let addr = listener.local_addr().expect("local addr");
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_clone = Arc::clone(&captured);

    tokio::spawn(async move {
        for (status_line, body) in responses {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                while let Ok(n) = socket.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&raw);
                    if let Some((head, tail)) = text.split_once("\r\n\r\n") {
                        let content_len = head
                            .lines()
                            .find_map(|line| {
                                let (k, v) = line.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if tail.len() >= content_len {
                            break;
                        }
                    }
                }
                let text = String::from_utf8_lossy(&raw).into_owned();
                let (head, body_str) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
                let request_line = head.lines().next().unwrap_or_default().to_owned();
                captured_clone.lock().unwrap().push(CapturedRequest {
                    request_line,
                    headers: head.to_owned(),
                    body: body_str.to_owned(),
                });
                let resp = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        }
    });

    (format!("http://{addr}"), captured)
}

#[tokio::test]
async fn remote_browser_command_without_session_resolves_active_or_auto_creates() {
    let (ctl_url, cap) = spawn_multi_capturing_http_server(vec![
        (
            "200 OK",
            r#"{"sessions":[{"id":"s_closed","state":"closed","updated_at_ms":9999},{"id":"s_live_7","state":"active","updated_at_ms":500}]}"#,
        ),
        (
            "200 OK",
            r#"{"ok":true,"data_json":"{\"opened\":true}","error":null,"duration_ms":2}"#,
        ),
    ])
    .await;

    let out = run_cli_from([
        "hb",
        "--ctl",
        &ctl_url,
        "--api-token",
        "tok-auto",
        "open",
        "https://example.com",
        "--json",
    ])
    .await
    .expect("remote open without --session");
    assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
    let reqs = cap.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[0].request_line.starts_with("GET /v1/sessions "));
    assert!(
        reqs[0]
            .headers
            .to_ascii_lowercase()
            .contains("authorization: bearer tok-auto")
    );
    assert!(
        reqs[1]
            .request_line
            .starts_with("POST /v1/sessions/s_live_7/exec "),
        "expected resolved session id, got: {}",
        reqs[1].request_line
    );

    let (ctl_url, cap) = spawn_multi_capturing_http_server(vec![
        ("200 OK", r#"{"sessions":[]}"#),
        ("201 Created", r#"{"session":{"id":"s_auto_99"}}"#),
        (
            "200 OK",
            r#"{"ok":true,"data_json":"{\"tree\":\"ok\"}","error":null,"duration_ms":1}"#,
        ),
    ])
    .await;

    let out = run_cli_from(["hb", "--ctl", &ctl_url, "snapshot", "-i", "--json"])
        .await
        .expect("remote snapshot auto-create session");
    assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
    let reqs = cap.lock().unwrap().clone();
    assert_eq!(reqs.len(), 3);
    assert!(reqs[0].request_line.starts_with("GET /v1/sessions "));
    assert!(reqs[1].request_line.starts_with("POST /v1/sessions "));
    assert!(
        reqs[2]
            .request_line
            .starts_with("POST /v1/sessions/s_auto_99/exec "),
        "expected auto-created session id, got: {}",
        reqs[2].request_line
    );
}

#[tokio::test]
async fn vps_init_script_fetches_ca_pinned_script_from_remote_ctl() {
    let (ctl_url, cap) = spawn_capturing_http_server(
        "200 OK",
        r##"{"node_id":"eu-node-1","script":"#!/usr/bin/env bash\n# CA-PINNED-FROM-CTL\n","ssh_argv":["ssh","--","root@eu-node-1","bash -s"]}"##,
    )
    .await;

    let out = run_cli_from([
        "hb",
        "--ctl",
        &ctl_url,
        "--api-token",
        "tok-boot",
        "vps",
        "init-script",
        "--name",
        "eu-node-1",
        "--zone",
        "eu-central",
        "--ctl-endpoint",
        "ctl.example.com:10000",
        "--json",
    ])
    .await
    .expect("remote vps init-script");
    assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);

    let payload: Value = serde_json::from_str(&out.stdout).expect("valid JSON");
    assert!(
        payload["script"]
            .as_str()
            .unwrap_or_default()
            .contains("# CA-PINNED-FROM-CTL")
    );

    let req = cap.lock().unwrap().clone().expect("captured bootstrap req");
    assert!(
        req.request_line
            .starts_with("POST /v1/nodes/bootstrap-script "),
        "unexpected request line: {}",
        req.request_line
    );
    assert!(
        req.headers
            .to_ascii_lowercase()
            .contains("authorization: bearer tok-boot")
    );
    let body: Value = serde_json::from_str(&req.body).expect("bootstrap JSON body");
    assert_eq!(body["node_name"], "eu-node-1");
    assert_eq!(body["zone"], "eu-central");
    assert_eq!(body["ctl_endpoint"], "ctl.example.com:10000");
}

#[test]
fn binary_entrypoint_end_to_end_smoke() {
    let run_out = Command::new(hb_bin())
        .args(["run", "--inline", "return 2 + 2"])
        .output()
        .expect("run hb binary");
    assert!(run_out.status.success());
    assert_eq!(String::from_utf8_lossy(&run_out.stdout).trim(), "4");

    let doctor_out = Command::new(hb_bin())
        .args(["doctor", "--json"])
        .output()
        .expect("run hb doctor --json");
    assert!(doctor_out.status.success());
    let report: DoctorReport =
        serde_json::from_slice(&doctor_out.stdout).expect("parse DoctorReport from binary");
    assert_eq!(report.default_engine, EngineKind::Chrome);
    assert_eq!(report.engines.len(), 5);
}

fn temp_runtime_dir(label: &str) -> PathBuf {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("hb-daemon-test-{pid}-{n}-{label}"));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

#[test]
fn daemon_state_file_enforces_0600_permissions_and_round_trips() {
    let dir = temp_runtime_dir("perms");
    let state_path = dir.join("vanta").join("local-node.json");
    let state = vanta::LocalNodeState {
        pid: 42424,
        bind_addr: "127.0.0.1:19999".to_owned(),
        api_token: "a".repeat(64),
        jwt_secret: "b".repeat(64),
        engine: "chrome".to_owned(),
    };

    vanta::daemon::write_state_file(&state_path, &state).expect("write state file");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&state_path)
            .expect("stat state file")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o600,
            "local-node.json must have 0600 permissions, got {:o}",
            mode
        );
    }

    let loaded = vanta::daemon::read_state_file(&state_path)
        .expect("read state file")
        .expect("state file present");
    assert_eq!(loaded, state);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn local_browser_command_reuses_healthy_local_node_without_ctl() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock local node");
    let addr = listener.local_addr().expect("mock local node addr");
    let captured = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let captured_clone = Arc::clone(&captured);

    let server_task = tokio::spawn(async move {
        for _ in 0..3 {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            while let Ok(n) = socket.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&raw);
                if let Some((head, tail)) = text.split_once("\r\n\r\n") {
                    let content_len = head
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if tail.len() >= content_len {
                        break;
                    }
                }
            }
            let text = String::from_utf8_lossy(&raw).into_owned();
            let (head, body_str) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
            let request_line = head.lines().next().unwrap_or_default().to_owned();
            captured_clone.lock().unwrap().push(CapturedRequest {
                request_line: request_line.clone(),
                headers: head.to_owned(),
                body: body_str.to_owned(),
            });

            let resp_body = if request_line.starts_with("GET /healthz ") {
                r#"{"status":"ok"}"#
            } else {
                r#"{"ok":true,"data_json":"{\"url\":\"https://example.com\",\"local_daemon\":true}","error":null,"duration_ms":2}"#
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                resp_body.len()
            );
            let _ = socket.write_all(resp.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });

    let runtime_dir = temp_runtime_dir("reuse");
    let state_path = runtime_dir.join("local-node.json");
    let token = "local-secret-token-0123456789abcdef";
    let jwt = "local-secret-jwt-0123456789abcdef0123456789abcdef";
    vanta::daemon::write_state_file(
        &state_path,
        &vanta::LocalNodeState {
            pid: std::process::id(),
            bind_addr: addr.to_string(),
            api_token: token.to_owned(),
            jwt_secret: jwt.to_owned(),
            engine: "chrome".to_owned(),
        },
    )
    .expect("write local-node.json");

    let runtime_dir_clone = runtime_dir.clone();
    let open_out = tokio::task::spawn_blocking(move || {
        Command::new(hb_bin())
            .env("VANTA_HOME", &runtime_dir_clone)
            .env_remove("VANTA_CTL_URL")
            .env_remove("VANTA_CTL_API_TOKEN")
            .args(["open", "https://example.com", "--json"])
            .output()
            .expect("run hb open without --ctl")
    })
    .await
    .expect("join hb open");
    assert!(
        open_out.status.success(),
        "hb open without --ctl must succeed against healthy local node; stderr: {}",
        String::from_utf8_lossy(&open_out.stderr)
    );
    let resp: Value = serde_json::from_slice(&open_out.stdout).expect("CommandResponse JSON");
    assert_eq!(resp.get("ok").and_then(Value::as_bool), Some(true));
    assert!(
        resp.get("data_json")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .contains("\"local_daemon\":true")
    );

    let runtime_dir_clone = runtime_dir.clone();
    let status_out = tokio::task::spawn_blocking(move || {
        Command::new(hb_bin())
            .env("VANTA_HOME", &runtime_dir_clone)
            .args(["daemon", "status", "--json"])
            .output()
            .expect("run hb daemon status")
    })
    .await
    .expect("join hb daemon status");
    assert!(status_out.status.success());
    let status_text = String::from_utf8_lossy(&status_out.stdout);
    assert!(
        !status_text.contains(token) && !status_text.contains(jwt),
        "daemon status must never leak secrets"
    );
    let status_val: Value = serde_json::from_str(&status_text).expect("DaemonStatus JSON");
    assert_eq!(
        status_val.get("running").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        status_val.get("bind_addr").and_then(Value::as_str),
        Some(addr.to_string().as_str())
    );

    let _ = server_task.await;
    let reqs = captured.lock().unwrap().clone();
    assert_eq!(reqs.len(), 3);
    assert!(reqs[0].request_line.starts_with("GET /healthz "));
    assert!(reqs[1].request_line.starts_with("POST /v1/exec "));
    assert!(
        reqs[1]
            .headers
            .to_ascii_lowercase()
            .contains(&format!("authorization: bearer {token}")),
        "POST /v1/exec must include Bearer api_token: {}",
        reqs[1].headers
    );
    let exec_body: Value = serde_json::from_str(&reqs[1].body).expect("exec JSON body");
    assert_eq!(
        exec_body.get("command").and_then(Value::as_str),
        Some("open")
    );

    let _ = std::fs::remove_dir_all(&runtime_dir);
}

#[tokio::test]
async fn local_daemon_reports_clean_error_when_vanta_node_binary_is_absent() {
    let err = vanta::daemon::locate_node_binary_with(
        Some(std::path::Path::new("/nonexistent/dir/hb")),
        Some("/nonexistent/dir/vanta-node"),
        Some(std::ffi::OsStr::new("/nonexistent/bin")),
    )
    .expect_err("missing vanta-node must return NotReady error");
    assert_eq!(err.code, ErrorCode::NotReady);
    assert!(
        err.message.contains("vanta-node"),
        "error message should mention vanta-node: {}",
        err.message
    );

    let runtime_dir = temp_runtime_dir("absent");
    let state_path = runtime_dir.join("vanta").join("local-node.json");
    let store_path = temp_store_path("absent-node");
    let executor = vanta::HbCliExecutor::new(
        EngineKind::Chrome,
        None,
        None,
        None,
        5_000,
        store_path.clone(),
    )
    .expect("build executor")
    .with_local_state_path(state_path)
    .with_node_bin_override(PathBuf::from("/nonexistent/path/to/vanta-node"));

    let resp = executor
        .execute_command(vanta_proto::CommandRequest {
            session_id: None,
            command: "open".to_owned(),
            args_json: r#"{"url":"https://example.com"}"#.to_owned(),
            timeout_ms: 5_000,
        })
        .await;
    assert!(!resp.ok);
    assert_eq!(
        resp.error.as_ref().map(|e| e.code),
        Some(ErrorCode::NotReady)
    );

    let _ = std::fs::remove_dir_all(&runtime_dir);
    let _ = std::fs::remove_file(&store_path);
}

#[tokio::test]
async fn six_node_commands_dispatch_cleanly_from_cli() {
    let cases: Vec<(Vec<&str>, &str)> = vec![
        (
            vec!["headers", "--header", "X-Test: 1", "--json"],
            "headers",
        ),
        (vec!["headers", "--clear", "--json"], "headers"),
        (vec!["highlight", "@e1", "--json"], "highlight"),
        (vec!["highlight", "--json"], "highlight"),
        (vec!["profiler", "start", "--json"], "profiler"),
        (
            vec!["profiler", "stop", "--path", "cpu.cpuprofile", "--json"],
            "profiler",
        ),
        (
            vec!["script", "--inline", "return 1 + 1", "--json"],
            "script",
        ),
        (vec!["scrollintoview", "@e7", "--json"], "scrollintoview"),
        (
            vec!["state", "export", "--path", "st.json", "--json"],
            "state",
        ),
    ];

    for (args, expected_cmd) in cases {
        let (ctl_url, cap) = spawn_capturing_http_server(
            "200 OK",
            r#"{"ok":true,"data_json":"{\"dispatched\":true}","error":null,"duration_ms":1}"#,
        )
        .await;

        let mut argv = vec!["hb", "--ctl", &ctl_url, "--session", "sid-m2"];
        argv.extend_from_slice(&args);

        let out = run_cli_from(argv.clone())
            .await
            .unwrap_or_else(|e| panic!("failed {argv:?}: {e}"));
        assert_eq!(
            out.exit_code, 0,
            "command {argv:?} failed: stdout={} stderr={}",
            out.stdout, out.stderr
        );

        let req = cap
            .lock()
            .unwrap()
            .clone()
            .expect("captured remote exec request");
        assert!(
            req.request_line
                .starts_with("POST /v1/sessions/sid-m2/exec ")
        );
        let body: Value = serde_json::from_str(&req.body).expect("CommandRequest JSON");
        assert_eq!(
            body.get("command").and_then(Value::as_str),
            Some(expected_cmd),
            "expected command '{expected_cmd}' for {argv:?}, got {body}"
        );
    }
}

#[tokio::test]
async fn session_subcommands_route_cleanly_to_remote_ctl() {
    let (ctl_url, cap) = spawn_capturing_http_server(
        "200 OK",
        r#"{"session":{"id":"s_chrome_2"},"escalated_from":"s_blood_1"}"#,
    )
    .await;
    let out = run_cli_from([
        "hb",
        "--ctl",
        &ctl_url,
        "--api-token",
        "tok-esc",
        "session",
        "escalate",
        "s_blood_1",
        "--json",
    ])
    .await
    .expect("hb session escalate");
    assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
    let req = cap.lock().unwrap().clone().expect("captured escalate req");
    assert!(
        req.request_line
            .starts_with("POST /v1/sessions/s_blood_1/escalate "),
        "unexpected request line: {}",
        req.request_line
    );
    assert!(
        req.headers
            .to_ascii_lowercase()
            .contains("authorization: bearer tok-esc")
    );

    for action in ["url", "mint"] {
        let (ctl_url, cap) = spawn_capturing_http_server(
            "200 OK",
            r#"{"session":{"id":"s_live_9"},"live_view_url":"/s/s_live_9?t=abc","read_only_url":"/s/s_live_9?ro=1&t=def"}"#,
        )
        .await;
        let out = run_cli_from([
            "hb",
            "--ctl",
            &ctl_url,
            "--api-token",
            "tok-link",
            "session",
            action,
            "s_live_9",
            "--json",
        ])
        .await
        .unwrap_or_else(|e| panic!("hb session {action} failed: {e}"));
        assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
        let req = cap.lock().unwrap().clone().expect("captured link req");
        assert!(
            req.request_line.starts_with("GET /v1/sessions/s_live_9 "),
            "unexpected request line for session {action}: {}",
            req.request_line
        );
    }

    for action in ["takeover", "read-only", "hibernate", "resume"] {
        let (ctl_url, cap) = spawn_capturing_http_server(
            "200 OK",
            r#"{"ok":true,"data_json":"{\"ok\":true}","error":null,"duration_ms":1}"#,
        )
        .await;
        let out = run_cli_from([
            "hb",
            "--ctl",
            &ctl_url,
            "--api-token",
            "tok-sess",
            "session",
            action,
            "s_ctrl_3",
            "--json",
        ])
        .await
        .unwrap_or_else(|e| panic!("hb session {action} failed: {e}"));
        assert_eq!(out.exit_code, 0, "stderr: {}", out.stderr);
        let req = cap.lock().unwrap().clone().expect("captured session req");
        assert!(
            req.request_line
                .starts_with("POST /v1/sessions/s_ctrl_3/exec "),
            "unexpected request line for session {action}: {}",
            req.request_line
        );
        let body: Value = serde_json::from_str(&req.body).expect("CommandRequest JSON");
        assert_eq!(body.get("command").and_then(Value::as_str), Some("session"));
        let args_val: Value = serde_json::from_str(
            body.get("args_json")
                .and_then(Value::as_str)
                .expect("args_json"),
        )
        .expect("parse args_json");
        assert_eq!(
            args_val.get("action").and_then(Value::as_str),
            Some(action),
            "expected action '{action}', got {args_val}"
        );
        assert_eq!(args_val.get("id").and_then(Value::as_str), Some("s_ctrl_3"));
    }
}

#[tokio::test]
async fn top_level_get_subcommand_dispatches_all_kinds() {
    struct GetCase<'a> {
        args: &'a [&'a str],
        kind: &'a str,
        target: Option<&'a str>,
        attr: Option<&'a str>,
    }

    let cases = [
        GetCase {
            args: &["get", "title", "--json"],
            kind: "title",
            target: None,
            attr: None,
        },
        GetCase {
            args: &["get", "url", "--json"],
            kind: "url",
            target: None,
            attr: None,
        },
        GetCase {
            args: &["get", "text", "@e1", "--json"],
            kind: "text",
            target: Some("@e1"),
            attr: None,
        },
        GetCase {
            args: &["get", "html", "--json"],
            kind: "html",
            target: None,
            attr: None,
        },
        GetCase {
            args: &["get", "value", "#email", "--json"],
            kind: "value",
            target: Some("#email"),
            attr: None,
        },
        GetCase {
            args: &["get", "attr", "a.cta", "href", "--json"],
            kind: "attr",
            target: Some("a.cta"),
            attr: Some("href"),
        },
        GetCase {
            args: &["get", "count", "li.item", "--json"],
            kind: "count",
            target: Some("li.item"),
            attr: None,
        },
        GetCase {
            args: &["get", "box", "@e5", "--json"],
            kind: "box",
            target: Some("@e5"),
            attr: None,
        },
    ];

    for case in cases {
        let (ctl_url, cap) = spawn_capturing_http_server(
            "200 OK",
            r#"{"ok":true,"data_json":"\"Example Domain\"","error":null,"duration_ms":1}"#,
        )
        .await;
        let mut argv = vec!["hb", "--ctl", &ctl_url, "--session", "sid-get"];
        argv.extend_from_slice(case.args);

        let out = run_cli_from(argv.clone())
            .await
            .unwrap_or_else(|e| panic!("failed {argv:?}: {e}"));
        assert_eq!(
            out.exit_code, 0,
            "command {argv:?} failed: stdout={} stderr={}",
            out.stdout, out.stderr
        );

        let req = cap.lock().unwrap().clone().expect("captured get req");
        assert!(
            req.request_line
                .starts_with("POST /v1/sessions/sid-get/exec ")
        );
        let body: Value = serde_json::from_str(&req.body).expect("CommandRequest JSON");
        assert_eq!(body.get("command").and_then(Value::as_str), Some("get"));
        let args_val: Value = serde_json::from_str(
            body.get("args_json")
                .and_then(Value::as_str)
                .expect("args_json"),
        )
        .expect("parse args_json");
        assert_eq!(
            args_val.get("kind").and_then(Value::as_str),
            Some(case.kind)
        );
        assert_eq!(args_val.get("target").and_then(Value::as_str), case.target);
        assert_eq!(args_val.get("attr").and_then(Value::as_str), case.attr);
    }
}
