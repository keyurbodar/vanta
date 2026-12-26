use crate::cli::{
    BatchArgs, Cli, ClickArgs, CloseArgs, Command, CommandsArgs, DaemonCommand, ExecArgs,
    FetchArgs, FillArgs, FlowCommand, FlowReplayArgs, GetCommand, HeadersArgs, HighlightArgs,
    OpenArgs, ProfileArgs, ProfilerArgs, RunArgs, ScriptArgs, ScrollIntoViewArgs, SessionCommand,
    SnapshotArgs, StateArgs, VpsAddArgs, VpsCommand, VpsInitScriptArgs,
};
use crate::daemon;
use crate::doctor;
use crate::executor::HbCliExecutor;
use serde_json::json;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use vanta_engines::resolve_engine;
use vanta_flow_core::FlowHeader;
use vanta_flow_io::{FetchRequest, FlowReplayOptions, FlowReplayOutcome, Tier0Client, replay_flow};
use vanta_mesh::{
    CgroupLimits, CtlTrust, NodeIdentity, VpsInitConfig, generate_systemd_unit,
    generate_vps_init_script,
};
use vanta_policy::{EgressConfig, EgressPolicy};
use vanta_proto::{
    CommandRequest, CommandResponse, EngineKind, ErrorCode, NodeHealth, VantaError,
    canonical_commands,
};
use vanta_script::{ScriptLimits, parse_batch_plan, run_batch, run_script, trace_to_jsonl};
use vanta_store::{HbStore, NodeRecord};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
}

impl CliOutput {
    pub fn ok(stdout: impl Into<String>) -> Self {
        Self {
            stdout: stdout.into(),
            stderr: String::new(),
            exit_code: 0,
        }
    }

    pub fn with_stderr(mut self, stderr: impl Into<String>) -> Self {
        self.stderr = stderr.into();
        self
    }

    pub fn failed(stdout: impl Into<String>, stderr: impl Into<String>) -> Self {
        Self {
            stdout: stdout.into(),
            stderr: stderr.into(),
            exit_code: 1,
        }
    }
}

pub fn resolve_cli_engine(explicit: Option<&str>) -> Result<EngineKind, VantaError> {
    let env_engine = std::env::var("VANTA_ENGINE").ok();
    resolve_engine(explicit, env_engine.as_deref())
}

pub fn default_store_path() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("vanta").join("hb.db");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("vanta")
            .join("hb.db");
    }
    std::env::temp_dir().join("vanta-hb.db")
}

pub async fn execute_cli(cli: Cli) -> Result<CliOutput, VantaError> {
    let engine = resolve_cli_engine(cli.engine.as_deref())?;
    let store_path = cli.store.clone().unwrap_or_else(default_store_path);
    let executor = HbCliExecutor::new(
        engine,
        cli.ctl.clone(),
        cli.api_token.clone(),
        cli.session.clone(),
        cli.timeout_ms,
        store_path.clone(),
    )?;

    match cli.command {
        Command::Commands(args) => handle_commands(args, cli.json),
        Command::Doctor => handle_doctor(engine, cli.json),
        Command::Fetch(args) => handle_fetch(args, cli.timeout_ms, cli.json).await,
        Command::Run(args) => handle_run(args, executor, cli.json).await,
        Command::Batch(args) => handle_batch(args, executor, cli.json).await,
        Command::Flow { action } => {
            handle_flow(action, &store_path, cli.timeout_ms, cli.json).await
        }
        Command::Vps { action } => {
            handle_vps(
                action,
                cli.ctl.as_deref(),
                cli.api_token.as_deref(),
                &store_path,
                cli.timeout_ms,
                cli.json,
            )
            .await
        }
        Command::Daemon { action } => handle_daemon(action, cli.timeout_ms, cli.json).await,
        Command::Mcp => {
            vanta_mcp::serve_stdio(executor).await.map_err(|err| {
                VantaError::with_detail(
                    ErrorCode::Internal,
                    "MCP stdio server terminated with error",
                    err.to_string(),
                )
            })?;
            Ok(CliOutput::ok(String::new()))
        }
        Command::Exec(args) => handle_exec(args, &executor, cli.json).await,
        Command::Open(args) => handle_open(args, &executor, cli.json).await,
        Command::Snapshot(args) => handle_snapshot(args, &executor, cli.json).await,
        Command::Get { kind } => handle_get(kind, &executor, cli.json).await,
        Command::Click(args) => handle_click(args, &executor, cli.json).await,
        Command::Fill(args) => handle_fill(args, &executor, cli.json).await,
        Command::Headers(args) => handle_headers(args, &executor, cli.json).await,
        Command::Highlight(args) => handle_highlight(args, &executor, cli.json).await,
        Command::Profiler(args) => handle_profiler(args, &executor, cli.json).await,
        Command::Script(args) => handle_script(args, &executor, cli.json).await,
        Command::ScrollIntoView(args) => handle_scrollintoview(args, &executor, cli.json).await,
        Command::State(args) => handle_state(args, &executor, cli.json).await,
        Command::Session { action } => {
            handle_session(action.unwrap_or(SessionCommand::List), &executor, cli.json).await
        }
        Command::Profile(args) => handle_profile(args, &executor, cli.json).await,
        Command::Close(args) => handle_close(args, &executor, cli.json).await,
    }
}

fn handle_commands(args: CommandsArgs, json_mode: bool) -> Result<CliOutput, VantaError> {
    let filter = args.group.as_deref().map(str::to_ascii_lowercase);
    let specs: Vec<_> = canonical_commands()
        .iter()
        .filter(|spec| match &filter {
            None => true,
            Some(wanted) => serde_json::to_value(spec.group)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .is_some_and(|g| g == *wanted),
        })
        .collect();

    if json_mode {
        let out = to_pretty_json(&specs)?;
        return Ok(CliOutput::ok(out));
    }

    let mut out = String::new();
    let _ = writeln!(
        out,
        "{:<18} {:<22} {:<5} {:<5} SUMMARY",
        "COMMAND", "GROUP", "MCP", "LUA"
    );
    let _ = writeln!(out, "{}", "-".repeat(88));
    for spec in specs {
        let group = serde_json::to_value(spec.group)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "unknown".to_owned());
        let mcp = if spec.expose_mcp { "yes" } else { "no" };
        let lua = if spec.expose_lua { "yes" } else { "no" };
        let _ = writeln!(
            out,
            "{:<18} {:<22} {:<5} {:<5} {}",
            spec.name, group, mcp, lua, spec.summary
        );
    }
    Ok(CliOutput::ok(out))
}

fn handle_doctor(engine: EngineKind, json_mode: bool) -> Result<CliOutput, VantaError> {
    let report = doctor::run_doctor(engine);
    if json_mode {
        Ok(CliOutput::ok(to_pretty_json(&report)?))
    } else {
        Ok(CliOutput::ok(doctor::format_doctor_table(&report)))
    }
}

async fn handle_fetch(
    args: FetchArgs,
    timeout_ms: u64,
    json_mode: bool,
) -> Result<CliOutput, VantaError> {
    let headers = parse_headers(&args.headers)?;
    let policy = build_egress_policy(args.allow_private)?;
    let client = Tier0Client::new(policy);

    let req = FetchRequest {
        url: args.url,
        method: args.method,
        headers,
        body: args.body,
        max_redirects: args.max_redirects,
        timeout_ms,
        cookies: Vec::new(),
    };

    let resp = client.fetch(req).await?;
    if json_mode {
        Ok(CliOutput::ok(to_pretty_json(&resp)?))
    } else {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "HTTP {} {} ({} ms)",
            resp.status, resp.final_url, resp.duration_ms
        );
        if !resp.body.is_empty() {
            out.push_str(&resp.body);
            if !resp.body.ends_with('\n') {
                out.push('\n');
            }
        }
        Ok(CliOutput::ok(out))
    }
}

async fn handle_run(
    args: RunArgs,
    mut executor: HbCliExecutor,
    json_mode: bool,
) -> Result<CliOutput, VantaError> {
    let source = load_inline_or_file(&args.script, args.inline, "script")?;
    let limits = build_script_limits(
        args.max_instructions,
        args.max_memory_mb,
        args.max_calls,
        args.tools.as_deref(),
    )?;

    let result = tokio::task::spawn_blocking(move || run_script(&source, &limits, &mut executor))
        .await
        .map_err(|err| {
            VantaError::with_detail(
                ErrorCode::Internal,
                "script runner task failed",
                err.to_string(),
            )
        })?;

    let trace_out = if args.trace {
        trace_to_jsonl(&result.trace)
    } else {
        String::new()
    };

    if json_mode {
        let stdout = to_pretty_json(&result)?;
        return if result.ok {
            Ok(CliOutput::ok(stdout).with_stderr(trace_out))
        } else {
            Ok(CliOutput::failed(stdout, trace_out))
        };
    }

    if result.ok {
        let mut stdout = result.value_json;
        if !stdout.ends_with('\n') {
            stdout.push('\n');
        }
        Ok(CliOutput::ok(stdout).with_stderr(trace_out))
    } else {
        let err_msg = result
            .error
            .as_ref()
            .map_or_else(|| "script failed".to_owned(), ToString::to_string);
        let mut stderr = trace_out;
        let _ = writeln!(stderr, "error: {err_msg}");
        Ok(CliOutput::failed(String::new(), stderr))
    }
}

async fn handle_batch(
    args: BatchArgs,
    mut executor: HbCliExecutor,
    json_mode: bool,
) -> Result<CliOutput, VantaError> {
    let raw_plan = load_inline_or_file(&args.plan, args.inline, "batch plan")?;
    let limits = build_script_limits(
        None,
        args.max_memory_mb,
        args.max_calls,
        args.tools.as_deref(),
    )?;
    let plan = parse_batch_plan(&raw_plan)?;
    plan.validate(&limits)?;

    let result = tokio::task::spawn_blocking(move || run_batch(&plan, &limits, &mut executor))
        .await
        .map_err(|err| {
            VantaError::with_detail(
                ErrorCode::Internal,
                "batch runner task failed",
                err.to_string(),
            )
        })?;

    let trace_out = if args.trace {
        trace_to_jsonl(&result.trace)
    } else {
        String::new()
    };

    if json_mode {
        let stdout = to_pretty_json(&result)?;
        return if result.ok {
            Ok(CliOutput::ok(stdout).with_stderr(trace_out))
        } else {
            Ok(CliOutput::failed(stdout, trace_out))
        };
    }

    if result.ok {
        let stdout = to_pretty_json(&result.results)?;
        Ok(CliOutput::ok(stdout).with_stderr(trace_out))
    } else {
        let err_msg = result
            .error
            .as_ref()
            .map_or_else(|| "batch failed".to_owned(), ToString::to_string);
        let mut stderr = trace_out;
        let _ = writeln!(stderr, "error: {err_msg}");
        Ok(CliOutput::failed(String::new(), stderr))
    }
}

async fn handle_flow(
    action: FlowCommand,
    store_path: &PathBuf,
    timeout_ms: u64,
    json_mode: bool,
) -> Result<CliOutput, VantaError> {
    let store = HbStore::open(store_path)?;

    match action {
        FlowCommand::List => {
            let flows = store.list_flows()?;
            if json_mode {
                return Ok(CliOutput::ok(to_pretty_json(&flows)?));
            }
            if flows.is_empty() {
                return Ok(CliOutput::ok("No recorded flows.\n"));
            }
            let mut out = String::new();
            let _ = writeln!(out, "{:<24} {:<8} ORIGIN", "NAME", "STEPS");
            let _ = writeln!(out, "{}", "-".repeat(64));
            for flow in flows {
                let origin = flow.origin.as_deref().unwrap_or("-");
                let _ = writeln!(out, "{:<24} {:<8} {}", flow.name, flow.steps.len(), origin);
            }
            Ok(CliOutput::ok(out))
        }
        FlowCommand::Show { name } => {
            let flow = store.get_flow(&name)?.ok_or_else(|| {
                VantaError::new(ErrorCode::NotFound, format!("flow '{name}' not found"))
            })?;
            Ok(CliOutput::ok(to_pretty_json(&flow)?))
        }
        FlowCommand::Replay(args) => handle_flow_replay(&store, args, timeout_ms, json_mode).await,
        FlowCommand::Delete { name } => {
            let deleted = store.delete_flow(&name)?;
            if !deleted {
                return Err(VantaError::new(
                    ErrorCode::NotFound,
                    format!("flow '{name}' not found"),
                ));
            }
            if json_mode {
                Ok(CliOutput::ok(to_pretty_json(
                    &json!({ "deleted": true, "name": name }),
                )?))
            } else {
                Ok(CliOutput::ok(format!("Deleted flow '{name}'.\n")))
            }
        }
    }
}

async fn handle_flow_replay(
    store: &HbStore,
    args: FlowReplayArgs,
    timeout_ms: u64,
    json_mode: bool,
) -> Result<CliOutput, VantaError> {
    let spec = store.get_flow(&args.name)?.ok_or_else(|| {
        VantaError::new(
            ErrorCode::NotFound,
            format!("flow '{}' not found", args.name),
        )
    })?;
    let params = parse_kv_params(&args.params)?;
    let auth_headers = parse_headers(&args.headers)?;
    let policy = build_egress_policy(args.allow_private)?;
    let options = FlowReplayOptions {
        auth_headers,
        timeout_ms,
        ..FlowReplayOptions::default()
    };

    let outcome = replay_flow(&spec, &params, &options, &policy).await?;

    if json_mode {
        return Ok(CliOutput::ok(to_pretty_json(&outcome)?));
    }

    match outcome {
        FlowReplayOutcome::Completed {
            steps,
            total_duration_ms,
        } => {
            let mut out = String::new();
            let _ = writeln!(
                out,
                "Flow '{}' completed ({} steps, {} ms)",
                args.name,
                steps.len(),
                total_duration_ms
            );
            for step in steps {
                let _ = writeln!(
                    out,
                    "  [{}] {} {} -> HTTP {} ({} ms)",
                    step.step_index, step.method, step.url, step.status, step.duration_ms
                );
            }
            Ok(CliOutput::ok(out))
        }
        FlowReplayOutcome::EscalationRequired {
            step_index,
            status,
            reason,
            completed_steps,
        } => {
            let mut out = String::new();
            let _ = writeln!(
                out,
                "ESCALATION REQUIRED for flow '{}' at step {} (HTTP {}): {}",
                args.name, step_index, status, reason
            );
            let _ = writeln!(
                out,
                "Completed {} step(s) before escalation; promote to a live browser session.",
                completed_steps.len()
            );
            Ok(CliOutput::ok(out))
        }
    }
}

async fn handle_vps(
    action: VpsCommand,
    global_ctl: Option<&str>,
    api_token: Option<&str>,
    store_path: &PathBuf,
    timeout_ms: u64,
    json_mode: bool,
) -> Result<CliOutput, VantaError> {
    match action {
        VpsCommand::InitScript(args) => {
            handle_vps_init_script(args, global_ctl, api_token, timeout_ms, json_mode).await
        }
        VpsCommand::List => {
            handle_vps_list(global_ctl, api_token, store_path, timeout_ms, json_mode).await
        }
        VpsCommand::Add(args) => {
            handle_vps_add(
                args, global_ctl, api_token, store_path, timeout_ms, json_mode,
            )
            .await
        }
        VpsCommand::Remove { id } => {
            handle_vps_remove(
                &id, global_ctl, api_token, store_path, timeout_ms, json_mode,
            )
            .await
        }
    }
}

async fn handle_vps_init_script(
    args: VpsInitScriptArgs,
    global_ctl: Option<&str>,
    api_token: Option<&str>,
    timeout_ms: u64,
    json_mode: bool,
) -> Result<CliOutput, VantaError> {
    if let Some(ctl_url) = global_ctl
        && (ctl_url.starts_with("http://") || ctl_url.starts_with("https://"))
    {
        let ctl_endpoint = match args.ctl_endpoint {
            Some(ep) => ep,
            None => derive_ctl_endpoint(ctl_url)?,
        };
        let ssh_target = args.ssh.unwrap_or_else(|| format!("root@{}", args.name));
        let client = build_http_client(timeout_ms)?;
        let url = format!(
            "{}/v1/nodes/bootstrap-script",
            ctl_url.trim_end_matches('/')
        );
        let payload = json!({
            "ssh_target": ssh_target,
            "node_name": args.name,
            "zone": args.zone,
            "ctl_endpoint": ctl_endpoint,
            "listen_port": args.listen_port,
            "binary_url": args.binary_url,
            "binary_sha256": args.binary_sha256,
        });
        let resp = apply_bearer_auth(client.post(&url).json(&payload), api_token)
            .send()
            .await
            .map_err(|err| {
                VantaError::with_detail(
                    ErrorCode::TransportFailed,
                    format!("failed to fetch bootstrap script from '{url}'"),
                    err.to_string(),
                )
            })?;
        let status = resp.status();
        let text = resp.text().await.map_err(|err| {
            VantaError::with_detail(
                ErrorCode::TransportFailed,
                "failed to read bootstrap script response",
                err.to_string(),
            )
        })?;
        if !status.is_success() {
            let code = if status.as_u16() == 400 {
                ErrorCode::InvalidArgument
            } else {
                ErrorCode::TransportFailed
            };
            return Err(VantaError::with_detail(
                code,
                format!(
                    "remote vanta-ctl rejected bootstrap script request (HTTP {})",
                    status.as_u16()
                ),
                text,
            ));
        }

        let parsed: serde_json::Value = serde_json::from_str(&text).map_err(|err| {
            VantaError::with_detail(
                ErrorCode::TransportFailed,
                "invalid JSON from POST /v1/nodes/bootstrap-script",
                err.to_string(),
            )
        })?;
        if json_mode {
            return Ok(CliOutput::ok(to_pretty_json(&parsed)?));
        }
        let script = parsed
            .get("script")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                VantaError::with_detail(
                    ErrorCode::TransportFailed,
                    "bootstrap script response missing 'script' field",
                    text,
                )
            })?;
        return Ok(CliOutput::ok(ensure_trailing_newline(script.to_owned())));
    }

    let ctl_endpoint = args
        .ctl_endpoint
        .as_deref()
        .or(global_ctl)
        .ok_or_else(|| {
            VantaError::new(
                ErrorCode::InvalidArgument,
                "vps init-script requires --ctl <host:port> or --ctl-endpoint <host:port>",
            )
        })?
        .to_owned();

    let ssh_target = args.ssh.unwrap_or_else(|| format!("root@{}", args.name));

    let identity = NodeIdentity::self_signed(&["vanta-node.local"])?;
    let ctl_cert = NodeIdentity::self_signed(&["vanta-ctl.local"])?;

    let config = VpsInitConfig {
        ssh_target,
        node_name: args.name,
        zone: args.zone,
        ctl_endpoint,
        listen_port: args.listen_port,
        binary_url: args.binary_url,
        binary_sha256: args.binary_sha256,
        identity,
        ctl_trust: CtlTrust::PinnedCert(ctl_cert.cert_pem().to_owned()),
        limits: CgroupLimits::default(),
    };

    let systemd_unit = generate_systemd_unit(&config)?;
    let script = generate_vps_init_script(&config)?;
    let ssh_argv = config.ssh_argv()?;

    if json_mode {
        let payload = json!({
            "node_name": config.node_name,
            "zone": config.zone,
            "ctl_endpoint": config.ctl_endpoint,
            "ssh_argv": ssh_argv,
            "systemd_unit": systemd_unit,
            "script": script,
        });
        return Ok(CliOutput::ok(to_pretty_json(&payload)?));
    }

    if args.systemd_only {
        Ok(CliOutput::ok(systemd_unit))
    } else {
        Ok(CliOutput::ok(script))
    }
}

fn derive_ctl_endpoint(ctl_url: &str) -> Result<String, VantaError> {
    let parsed = reqwest::Url::parse(ctl_url).map_err(|err| {
        VantaError::with_detail(
            ErrorCode::InvalidArgument,
            format!("invalid --ctl URL '{ctl_url}'"),
            err.to_string(),
        )
    })?;
    let host = parsed.host_str().ok_or_else(|| {
        VantaError::new(
            ErrorCode::InvalidArgument,
            format!("--ctl URL '{ctl_url}' is missing a host"),
        )
    })?;
    let port = parsed.port_or_known_default().unwrap_or(7443);
    Ok(format!("{host}:{port}"))
}

async fn handle_vps_list(
    global_ctl: Option<&str>,
    api_token: Option<&str>,
    store_path: &PathBuf,
    timeout_ms: u64,
    json_mode: bool,
) -> Result<CliOutput, VantaError> {
    if let Some(ctl_url) = global_ctl {
        let client = build_http_client(timeout_ms)?;
        let url = format!("{}/v1/nodes", ctl_url.trim_end_matches('/'));
        let resp = apply_bearer_auth(client.get(&url), api_token)
            .send()
            .await
            .map_err(|err| {
                VantaError::with_detail(
                    ErrorCode::TransportFailed,
                    format!("failed to list nodes from '{url}'"),
                    err.to_string(),
                )
            })?;
        let status = resp.status();
        let text = resp.text().await.map_err(|err| {
            VantaError::with_detail(
                ErrorCode::TransportFailed,
                "failed to read node list response",
                err.to_string(),
            )
        })?;
        if !status.is_success() {
            return Err(VantaError::with_detail(
                ErrorCode::TransportFailed,
                format!(
                    "remote vanta-ctl rejected node list (HTTP {})",
                    status.as_u16()
                ),
                text,
            ));
        }
        return Ok(CliOutput::ok(ensure_trailing_newline(text)));
    }

    let store = HbStore::open(store_path)?;
    let nodes = store.list_nodes()?;
    if json_mode {
        return Ok(CliOutput::ok(to_pretty_json(&nodes)?));
    }
    if nodes.is_empty() {
        return Ok(CliOutput::ok("No VPS nodes registered.\n"));
    }
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{:<18} {:<14} {:<26} {:<10} SESSIONS",
        "ID", "ZONE", "ENDPOINT", "HEALTH"
    );
    let _ = writeln!(out, "{}", "-".repeat(80));
    for node in nodes {
        let _ = writeln!(
            out,
            "{:<18} {:<14} {:<26} {:<10} {}",
            node.id,
            node.zone,
            node.endpoint,
            format!("{:?}", node.health).to_ascii_lowercase(),
            node.active_sessions
        );
    }
    Ok(CliOutput::ok(out))
}

async fn handle_vps_add(
    args: VpsAddArgs,
    global_ctl: Option<&str>,
    api_token: Option<&str>,
    store_path: &PathBuf,
    timeout_ms: u64,
    json_mode: bool,
) -> Result<CliOutput, VantaError> {
    let engines = if args.engines.is_empty() {
        vec![EngineKind::Chrome]
    } else {
        args.engines
            .iter()
            .map(|name| {
                EngineKind::parse(name).ok_or_else(|| {
                    VantaError::new(
                        ErrorCode::InvalidArgument,
                        format!("unknown engine '{name}'"),
                    )
                })
            })
            .collect::<Result<Vec<_>, _>>()?
    };

    let node = NodeRecord {
        id: args.id,
        zone: args.zone,
        endpoint: args.endpoint,
        health: NodeHealth::Healthy,
        tags: args.tags,
        engines,
        ram_total_mb: args.ram_total_mb,
        ram_used_mb: 0,
        active_sessions: 0,
        last_heartbeat_ms: unix_now_ms(),
    };

    if let Some(ctl_url) = global_ctl {
        let client = build_http_client(timeout_ms)?;
        let url = format!("{}/v1/nodes/register", ctl_url.trim_end_matches('/'));
        let payload = json!({
            "id": node.id,
            "zone": node.zone,
            "endpoint": node.endpoint,
            "health": node.health,
            "engines": node.engines,
            "tags": node.tags,
            "ram_total_mb": node.ram_total_mb,
            "ram_used_mb": node.ram_used_mb,
            "active_sessions": node.active_sessions,
        });
        let resp = apply_bearer_auth(client.post(&url).json(&payload), api_token)
            .send()
            .await
            .map_err(|err| {
                VantaError::with_detail(
                    ErrorCode::TransportFailed,
                    format!("failed to register node at '{url}'"),
                    err.to_string(),
                )
            })?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(VantaError::with_detail(
                ErrorCode::TransportFailed,
                format!("remote vanta-ctl rejected node registration (HTTP {status})"),
                body,
            ));
        }
    } else {
        let store = HbStore::open(store_path)?;
        store.upsert_node(&node)?;
    }

    if json_mode {
        Ok(CliOutput::ok(to_pretty_json(&node)?))
    } else {
        Ok(CliOutput::ok(format!(
            "Registered VPS node '{}' ({}) at {}\n",
            node.id, node.zone, node.endpoint
        )))
    }
}

async fn handle_vps_remove(
    id: &str,
    global_ctl: Option<&str>,
    api_token: Option<&str>,
    store_path: &PathBuf,
    timeout_ms: u64,
    json_mode: bool,
) -> Result<CliOutput, VantaError> {
    if let Some(ctl_url) = global_ctl {
        let client = build_http_client(timeout_ms)?;
        let url = format!("{}/v1/nodes/{id}", ctl_url.trim_end_matches('/'));
        let resp = apply_bearer_auth(client.delete(&url), api_token)
            .send()
            .await
            .map_err(|err| {
                VantaError::with_detail(
                    ErrorCode::TransportFailed,
                    format!("failed to remove node at '{url}'"),
                    err.to_string(),
                )
            })?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            return Err(VantaError::with_detail(
                ErrorCode::TransportFailed,
                format!("remote vanta-ctl failed to remove node '{id}' (HTTP {status})"),
                body,
            ));
        }
    } else {
        let store = HbStore::open(store_path)?;
        let deleted = store.delete_node(id)?;
        if !deleted {
            return Err(VantaError::new(
                ErrorCode::NotFound,
                format!("VPS node '{id}' not found"),
            ));
        }
    }

    if json_mode {
        Ok(CliOutput::ok(to_pretty_json(
            &json!({ "removed": true, "id": id }),
        )?))
    } else {
        Ok(CliOutput::ok(format!("Removed VPS node '{id}'.\n")))
    }
}

async fn handle_exec(
    args: ExecArgs,
    executor: &HbCliExecutor,
    json_mode: bool,
) -> Result<CliOutput, VantaError> {
    let req = CommandRequest {
        session_id: executor.session_id().map(str::to_owned),
        command: args.command,
        args_json: args.args_json,
        timeout_ms: executor.timeout_ms(),
    };
    let resp = executor.execute_command(req).await;
    format_command_response(resp, json_mode)
}

async fn handle_open(
    args: OpenArgs,
    executor: &HbCliExecutor,
    json_mode: bool,
) -> Result<CliOutput, VantaError> {
    dispatch_alias(
        executor,
        "open",
        json!({ "url": args.url }),
        None,
        json_mode,
    )
    .await
}

async fn handle_snapshot(
    args: SnapshotArgs,
    executor: &HbCliExecutor,
    json_mode: bool,
) -> Result<CliOutput, VantaError> {
    dispatch_alias(
        executor,
        "snapshot",
        json!({ "interactive": args.interactive, "diff": args.diff }),
        None,
        json_mode,
    )
    .await
}

async fn handle_click(
    args: ClickArgs,
    executor: &HbCliExecutor,
    json_mode: bool,
) -> Result<CliOutput, VantaError> {
    dispatch_alias(
        executor,
        "click",
        json!({ "target": args.target }),
        None,
        json_mode,
    )
    .await
}

async fn handle_fill(
    args: FillArgs,
    executor: &HbCliExecutor,
    json_mode: bool,
) -> Result<CliOutput, VantaError> {
    dispatch_alias(
        executor,
        "fill",
        json!({ "target": args.target, "value": args.value }),
        None,
        json_mode,
    )
    .await
}

async fn handle_get(
    kind: GetCommand,
    executor: &HbCliExecutor,
    json_mode: bool,
) -> Result<CliOutput, VantaError> {
    let payload = match kind {
        GetCommand::Title => json!({ "kind": "title" }),
        GetCommand::Url => json!({ "kind": "url" }),
        GetCommand::Text { target } => match target {
            Some(target) => json!({ "kind": "text", "target": target }),
            None => json!({ "kind": "text" }),
        },
        GetCommand::Html { target } => match target {
            Some(target) => json!({ "kind": "html", "target": target }),
            None => json!({ "kind": "html" }),
        },
        GetCommand::Value { target } => json!({ "kind": "value", "target": target }),
        GetCommand::Attr { target, attr } => {
            json!({ "kind": "attr", "target": target, "attr": attr })
        }
        GetCommand::Count { target } => json!({ "kind": "count", "target": target }),
        GetCommand::Box { target } => json!({ "kind": "box", "target": target }),
        GetCommand::Styles { target, property } => match property {
            Some(property) => json!({ "kind": "styles", "target": target, "attr": property }),
            None => json!({ "kind": "styles", "target": target }),
        },
    };
    dispatch_alias(executor, "get", payload, None, json_mode).await
}

async fn handle_session(
    action: SessionCommand,
    executor: &HbCliExecutor,
    json_mode: bool,
) -> Result<CliOutput, VantaError> {
    let (payload, session_override) = match action {
        SessionCommand::List => (json!({ "action": "list" }), None),
        SessionCommand::Create(args) => {
            let mut body = serde_json::Map::new();
            body.insert(
                "action".to_owned(),
                serde_json::Value::String("create".to_owned()),
            );
            if let Some(render_mode) = args.render_mode {
                body.insert(
                    "render_mode".to_owned(),
                    serde_json::Value::String(render_mode),
                );
            }
            if let Some(profile) = args.profile {
                body.insert("profile".to_owned(), serde_json::Value::String(profile));
            }
            if let Some(zone) = args.zone {
                body.insert("zone".to_owned(), serde_json::Value::String(zone));
            }
            if args.read_only {
                body.insert("read_only".to_owned(), serde_json::Value::Bool(true));
            }
            (serde_json::Value::Object(body), None)
        }
        SessionCommand::Info(args) => {
            let id = args.resolved_id();
            (json!({ "action": "info", "id": id }), id)
        }
        SessionCommand::Close(args) => {
            let id = args.resolved_id();
            (json!({ "action": "close", "id": id }), id)
        }
        SessionCommand::Mint(args) => {
            let id = args.resolved_id();
            (
                json!({ "action": "mint", "id": id, "read_only": args.read_only }),
                id,
            )
        }
        SessionCommand::Url(args) => {
            let id = args.resolved_id();
            (
                json!({ "action": "url", "id": id, "read_only": args.read_only }),
                id,
            )
        }
        SessionCommand::Takeover(args) => {
            let id = args.resolved_id();
            (
                json!({ "action": "takeover", "id": id, "release": args.release }),
                id,
            )
        }
        SessionCommand::ReadOnly(args) => {
            let id = args.resolved_id();
            (
                json!({ "action": "read-only", "id": id, "read_only": !args.disable }),
                id,
            )
        }
        SessionCommand::Hibernate(args) => {
            let id = args.resolved_id();
            (json!({ "action": "hibernate", "id": id }), id)
        }
        SessionCommand::Resume(args) => {
            let id = args.resolved_id();
            (json!({ "action": "resume", "id": id }), id)
        }
        SessionCommand::Escalate(args) => {
            let id = args.resolved_id();
            (json!({ "action": "escalate", "id": id }), id)
        }
    };
    dispatch_alias(executor, "session", payload, session_override, json_mode).await
}

async fn handle_profile(
    args: ProfileArgs,
    executor: &HbCliExecutor,
    json_mode: bool,
) -> Result<CliOutput, VantaError> {
    dispatch_alias(
        executor,
        "profile",
        json!({ "action": args.action, "name": args.name }),
        None,
        json_mode,
    )
    .await
}

async fn handle_close(
    args: CloseArgs,
    executor: &HbCliExecutor,
    json_mode: bool,
) -> Result<CliOutput, VantaError> {
    dispatch_alias(executor, "close", json!({}), args.id, json_mode).await
}

async fn handle_daemon(
    action: DaemonCommand,
    timeout_ms: u64,
    json_mode: bool,
) -> Result<CliOutput, VantaError> {
    let client = build_http_client(timeout_ms)?;
    let state_path = daemon::default_state_path();
    match action {
        DaemonCommand::Status => {
            let status = daemon::daemon_status(&client, &state_path).await;
            if json_mode {
                return Ok(CliOutput::ok(to_pretty_json(&status)?));
            }
            if status.running {
                let mut out = String::new();
                let _ = writeln!(
                    out,
                    "Local vanta-node daemon: running (pid={}, bind={}, engine={})",
                    status.pid.unwrap_or(0),
                    status.bind_addr.as_deref().unwrap_or("-"),
                    status.engine.as_deref().unwrap_or("-"),
                );
                let _ = writeln!(out, "State file: {}", status.state_path.display());
                Ok(CliOutput::ok(out))
            } else {
                Ok(CliOutput::ok(format!(
                    "Local vanta-node daemon: stopped (state file: {})\n",
                    status.state_path.display()
                )))
            }
        }
        DaemonCommand::Stop => {
            let result = daemon::daemon_stop(&client, &state_path).await?;
            if json_mode {
                return Ok(CliOutput::ok(to_pretty_json(&result)?));
            }
            if result.stopped {
                Ok(CliOutput::ok(format!(
                    "Stopped local vanta-node daemon (pid={}).\n",
                    result.pid.unwrap_or(0)
                )))
            } else {
                Ok(CliOutput::ok("No running local vanta-node daemon found.\n"))
            }
        }
    }
}

async fn handle_headers(
    args: HeadersArgs,
    executor: &HbCliExecutor,
    json_mode: bool,
) -> Result<CliOutput, VantaError> {
    if args.clear {
        return dispatch_alias(
            executor,
            "headers",
            json!({ "clear": true }),
            None,
            json_mode,
        )
        .await;
    }

    let mut map = serde_json::Map::new();
    if let Some(raw_json) = args.headers_json.as_deref() {
        let parsed: serde_json::Value = serde_json::from_str(raw_json).map_err(|err| {
            VantaError::with_detail(
                ErrorCode::InvalidArgument,
                "invalid --headers-json payload",
                err.to_string(),
            )
        })?;
        let obj = parsed.as_object().ok_or_else(|| {
            VantaError::new(
                ErrorCode::InvalidArgument,
                "--headers-json must be a JSON object",
            )
        })?;
        for (k, v) in obj {
            if !v.is_string() {
                return Err(VantaError::new(
                    ErrorCode::InvalidArgument,
                    format!("header '{k}' value must be a string"),
                ));
            }
            map.insert(k.clone(), v.clone());
        }
    }

    for header in parse_headers(&args.headers)? {
        map.insert(header.name, serde_json::Value::String(header.value));
    }

    if map.is_empty() {
        return Err(VantaError::new(
            ErrorCode::InvalidArgument,
            "headers requires --header 'Key: Value', --headers-json '{...}', or --clear",
        ));
    }

    dispatch_alias(
        executor,
        "headers",
        json!({ "headers": serde_json::Value::Object(map) }),
        None,
        json_mode,
    )
    .await
}

async fn handle_highlight(
    args: HighlightArgs,
    executor: &HbCliExecutor,
    json_mode: bool,
) -> Result<CliOutput, VantaError> {
    let payload = match args.target {
        Some(target) => json!({ "target": target }),
        None => json!({}),
    };
    dispatch_alias(executor, "highlight", payload, None, json_mode).await
}

async fn handle_profiler(
    args: ProfilerArgs,
    executor: &HbCliExecutor,
    json_mode: bool,
) -> Result<CliOutput, VantaError> {
    let mut payload = serde_json::Map::new();
    payload.insert("action".to_owned(), serde_json::Value::String(args.action));
    if let Some(path) = args.path {
        payload.insert("path".to_owned(), serde_json::Value::String(path));
    }
    dispatch_alias(
        executor,
        "profiler",
        serde_json::Value::Object(payload),
        None,
        json_mode,
    )
    .await
}

async fn handle_script(
    args: ScriptArgs,
    executor: &HbCliExecutor,
    json_mode: bool,
) -> Result<CliOutput, VantaError> {
    let mut payload = serde_json::Map::new();
    if args.inline {
        payload.insert("script".to_owned(), serde_json::Value::String(args.script));
    } else if let Ok(source) = std::fs::read_to_string(&args.script) {
        payload.insert("script".to_owned(), serde_json::Value::String(source));
    } else {
        payload.insert("path".to_owned(), serde_json::Value::String(args.script));
    }
    if let Some(max_steps) = args.max_steps {
        payload.insert("max_steps".to_owned(), json!(max_steps));
    }
    if let Some(max_instructions) = args.max_instructions {
        payload.insert("max_instructions".to_owned(), json!(max_instructions));
    }
    dispatch_alias(
        executor,
        "script",
        serde_json::Value::Object(payload),
        None,
        json_mode,
    )
    .await
}

async fn handle_scrollintoview(
    args: ScrollIntoViewArgs,
    executor: &HbCliExecutor,
    json_mode: bool,
) -> Result<CliOutput, VantaError> {
    dispatch_alias(
        executor,
        "scrollintoview",
        json!({ "target": args.target }),
        None,
        json_mode,
    )
    .await
}

async fn handle_state(
    args: StateArgs,
    executor: &HbCliExecutor,
    json_mode: bool,
) -> Result<CliOutput, VantaError> {
    let mut payload = serde_json::Map::new();
    payload.insert("action".to_owned(), serde_json::Value::String(args.action));
    if let Some(path) = args.path {
        payload.insert("path".to_owned(), serde_json::Value::String(path));
    }
    if let Some(raw_state) = args.state_json {
        let parsed: serde_json::Value = serde_json::from_str(&raw_state).map_err(|err| {
            VantaError::with_detail(
                ErrorCode::InvalidArgument,
                "invalid --state-json payload",
                err.to_string(),
            )
        })?;
        payload.insert("state".to_owned(), parsed);
    }
    dispatch_alias(
        executor,
        "state",
        serde_json::Value::Object(payload),
        None,
        json_mode,
    )
    .await
}

async fn dispatch_alias(
    executor: &HbCliExecutor,
    command: &str,
    args_val: serde_json::Value,
    session_override: Option<String>,
    json_mode: bool,
) -> Result<CliOutput, VantaError> {
    let req = CommandRequest {
        session_id: session_override.or_else(|| executor.session_id().map(str::to_owned)),
        command: command.to_owned(),
        args_json: args_val.to_string(),
        timeout_ms: executor.timeout_ms(),
    };
    let resp = executor.execute_command(req).await;
    format_command_response(resp, json_mode)
}

fn format_command_response(
    resp: CommandResponse,
    json_mode: bool,
) -> Result<CliOutput, VantaError> {
    if json_mode {
        let out = to_pretty_json(&resp)?;
        return if resp.ok {
            Ok(CliOutput::ok(out))
        } else {
            Ok(CliOutput::failed(out, String::new()))
        };
    }

    if resp.ok {
        let pretty = serde_json::from_str::<serde_json::Value>(&resp.data_json)
            .ok()
            .and_then(|v| serde_json::to_string_pretty(&v).ok())
            .unwrap_or(resp.data_json);
        Ok(CliOutput::ok(ensure_trailing_newline(pretty)))
    } else {
        let err_msg = resp
            .error
            .as_ref()
            .map_or_else(|| "command failed".to_owned(), ToString::to_string);
        Ok(CliOutput::failed(
            String::new(),
            format!("error: {err_msg}\n"),
        ))
    }
}

fn build_egress_policy(allow_private: bool) -> Result<EgressPolicy, VantaError> {
    if allow_private {
        EgressPolicy::new(&EgressConfig {
            allow_private_networks: true,
            ..EgressConfig::default()
        })
    } else {
        Ok(EgressPolicy::default())
    }
}

fn build_script_limits(
    max_instructions: Option<u64>,
    max_memory_mb: Option<usize>,
    max_calls: Option<usize>,
    tools: Option<&str>,
) -> Result<ScriptLimits, VantaError> {
    let mut limits = ScriptLimits::default();
    if let Some(n) = max_instructions {
        if n == 0 {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "--max-instructions must be greater than zero",
            ));
        }
        limits.max_instructions = n;
    }
    if let Some(mb) = max_memory_mb {
        if mb == 0 {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "--max-memory-mb must be greater than zero",
            ));
        }
        limits.max_memory_bytes = mb.saturating_mul(1024 * 1024);
    }
    if let Some(calls) = max_calls {
        limits.max_tool_calls = calls;
    }
    if let Some(raw_tools) = tools {
        let parsed: Vec<String> = raw_tools
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        limits = limits.with_allowed_tools(parsed);
    }
    Ok(limits)
}

fn load_inline_or_file(value: &str, inline: bool, kind: &str) -> Result<String, VantaError> {
    if inline {
        Ok(value.to_owned())
    } else {
        std::fs::read_to_string(value).map_err(|err| {
            VantaError::with_detail(
                ErrorCode::NotFound,
                format!("failed to read {kind} file '{value}'"),
                err.to_string(),
            )
        })
    }
}

fn parse_headers(raw_headers: &[String]) -> Result<Vec<FlowHeader>, VantaError> {
    let mut out = Vec::with_capacity(raw_headers.len());
    for raw in raw_headers {
        let (name, value) = raw.split_once(':').ok_or_else(|| {
            VantaError::new(
                ErrorCode::InvalidArgument,
                format!("invalid header '{raw}': expected 'Name: Value'"),
            )
        })?;
        let name = name.trim();
        if name.is_empty() {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                format!("invalid header '{raw}': header name must not be empty"),
            ));
        }
        out.push(FlowHeader::new(name, value.trim()));
    }
    Ok(out)
}

fn parse_kv_params(raw_params: &[String]) -> Result<BTreeMap<String, String>, VantaError> {
    let mut out = BTreeMap::new();
    for raw in raw_params {
        let (key, val) = raw.split_once('=').ok_or_else(|| {
            VantaError::new(
                ErrorCode::InvalidArgument,
                format!("invalid param '{raw}': expected 'key=value'"),
            )
        })?;
        let key = key.trim();
        if key.is_empty() {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                format!("invalid param '{raw}': key must not be empty"),
            ));
        }
        out.insert(key.to_owned(), val.to_owned());
    }
    Ok(out)
}

fn apply_bearer_auth(
    req: reqwest::RequestBuilder,
    api_token: Option<&str>,
) -> reqwest::RequestBuilder {
    if let Some(token) = api_token.filter(|t| !t.is_empty()) {
        req.bearer_auth(token)
    } else {
        req
    }
}

fn build_http_client(timeout_ms: u64) -> Result<reqwest::Client, VantaError> {
    reqwest::Client::builder()
        .timeout(Duration::from_millis(timeout_ms.max(1)))
        .build()
        .map_err(|err| {
            VantaError::with_detail(
                ErrorCode::Internal,
                "failed to initialize HTTP client",
                err.to_string(),
            )
        })
}

fn to_pretty_json<T: serde::Serialize + ?Sized>(value: &T) -> Result<String, VantaError> {
    let mut s = serde_json::to_string_pretty(value).map_err(|err| {
        VantaError::with_detail(
            ErrorCode::Internal,
            "failed to serialize JSON output",
            err.to_string(),
        )
    })?;
    s.push('\n');
    Ok(s)
}

fn ensure_trailing_newline(mut s: String) -> String {
    if !s.is_empty() && !s.ends_with('\n') {
        s.push('\n');
    }
    s
}

fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}
