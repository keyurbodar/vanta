use crate::daemon;
use crate::doctor;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use vanta_flow_io::{FetchRequest, Tier0Client};
use vanta_mcp::{McpCommandExecutor, async_trait};
use vanta_proto::{
    CommandRequest, CommandResponse, EngineKind, ErrorCode, VantaError, canonical_commands,
    find_command,
};
use vanta_script::ScriptExecutor;
use vanta_store::HbStore;

const EXTRA_NODE_COMMANDS: &[&str] = &[
    "headers",
    "highlight",
    "profiler",
    "script",
    "scrollintoview",
    "state",
];

fn is_supported_command(name: &str) -> bool {
    find_command(name).is_some() || EXTRA_NODE_COMMANDS.contains(&name)
}

#[derive(Debug, Clone)]
pub struct HbCliExecutor {
    engine: EngineKind,
    ctl_url: Option<String>,
    api_token: Option<String>,
    session_id: Option<String>,
    timeout_ms: u64,
    store_path: PathBuf,
    local_state_path: PathBuf,
    node_bin_override: Option<PathBuf>,
    http: reqwest::Client,
}

impl HbCliExecutor {
    pub fn new(
        engine: EngineKind,
        ctl_url: Option<String>,
        api_token: Option<String>,
        session_id: Option<String>,
        timeout_ms: u64,
        store_path: PathBuf,
    ) -> Result<Self, VantaError> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(timeout_ms.max(1)))
            .build()
            .map_err(|err| {
                VantaError::with_detail(
                    ErrorCode::Internal,
                    "failed to initialize HTTP client",
                    err.to_string(),
                )
            })?;

        Ok(Self {
            engine,
            ctl_url: ctl_url.map(|u| u.trim_end_matches('/').to_owned()),
            api_token: api_token.filter(|t| !t.is_empty()),
            session_id,
            timeout_ms,
            store_path,
            local_state_path: daemon::default_state_path(),
            node_bin_override: None,
            http,
        })
    }

    pub fn with_local_state_path(mut self, path: PathBuf) -> Self {
        self.local_state_path = path;
        self
    }

    pub fn with_node_bin_override(mut self, path: PathBuf) -> Self {
        self.node_bin_override = Some(path);
        self
    }

    pub fn local_state_path(&self) -> &Path {
        &self.local_state_path
    }

    pub fn engine(&self) -> EngineKind {
        self.engine
    }

    pub fn ctl_url(&self) -> Option<&str> {
        self.ctl_url.as_deref()
    }

    pub fn api_token(&self) -> Option<&str> {
        self.api_token.as_deref()
    }

    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    pub fn timeout_ms(&self) -> u64 {
        self.timeout_ms
    }

    pub fn store_path(&self) -> &PathBuf {
        &self.store_path
    }

    pub async fn execute_command(&self, mut req: CommandRequest) -> CommandResponse {
        let started = Instant::now();

        if req.session_id.is_none() {
            req.session_id = self.session_id.clone();
        }
        if req.timeout_ms == 0 {
            req.timeout_ms = self.timeout_ms;
        }

        if !is_supported_command(&req.command) {
            return CommandResponse::err(
                VantaError::new(
                    ErrorCode::NotFound,
                    format!("unknown command '{}'", req.command),
                ),
                elapsed_ms(started),
            );
        }

        let parsed_args: Value = match serde_json::from_str::<Value>(&req.args_json) {
            Ok(v) if v.is_object() => v,
            Ok(_) => {
                return CommandResponse::err(
                    VantaError::new(
                        ErrorCode::InvalidArgument,
                        "command args_json must be a JSON object",
                    ),
                    elapsed_ms(started),
                );
            }
            Err(err) => {
                return CommandResponse::err(
                    VantaError::with_detail(
                        ErrorCode::InvalidArgument,
                        "invalid command args_json",
                        err.to_string(),
                    ),
                    elapsed_ms(started),
                );
            }
        };

        if let Some(ctl_url) = &self.ctl_url {
            return self
                .dispatch_remote(ctl_url, &req, &parsed_args, started)
                .await;
        }

        self.dispatch_local(&req, parsed_args, started).await
    }

    async fn dispatch_remote(
        &self,
        ctl_url: &str,
        req: &CommandRequest,
        args: &Value,
        started: Instant,
    ) -> CommandResponse {
        let timeout = Duration::from_millis(req.timeout_ms.max(1));

        let (endpoint, mut builder) = if req.command == "session" {
            let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
            match action {
                "list" => {
                    let url = format!("{ctl_url}/v1/sessions");
                    (url.clone(), self.http.get(&url))
                }
                "new" | "create" => {
                    let url = format!("{ctl_url}/v1/sessions");
                    let mut body = serde_json::Map::new();
                    let engine_val = args
                        .get("engine")
                        .and_then(Value::as_str)
                        .unwrap_or(self.engine.as_str());
                    body.insert("engine".to_owned(), Value::String(engine_val.to_owned()));
                    for key in [
                        "render_mode",
                        "viewport",
                        "profile",
                        "profile_name",
                        "profile_mode",
                        "vps_target",
                        "zone",
                        "proxy_url",
                        "user_agent",
                        "idle_timeout_secs",
                        "read_only_default",
                        "read_only",
                        "stealth",
                    ] {
                        if let Some(val) = args.get(key)
                            && !val.is_null()
                        {
                            body.insert(key.to_owned(), val.clone());
                        }
                    }
                    (url.clone(), self.http.post(&url).json(&Value::Object(body)))
                }
                "info" | "get" | "inspect" | "url" | "mint" => {
                    let Some(sid) = args
                        .get("id")
                        .and_then(Value::as_str)
                        .or(req.session_id.as_deref())
                    else {
                        return CommandResponse::err(
                            VantaError::new(
                                ErrorCode::InvalidArgument,
                                format!("session {action} requires <id>, --id, or --session"),
                            ),
                            elapsed_ms(started),
                        );
                    };
                    let url = format!("{ctl_url}/v1/sessions/{sid}");
                    (url.clone(), self.http.get(&url))
                }
                "close" | "delete" => {
                    let Some(sid) = args
                        .get("id")
                        .and_then(Value::as_str)
                        .or(req.session_id.as_deref())
                    else {
                        return CommandResponse::err(
                            VantaError::new(
                                ErrorCode::InvalidArgument,
                                "session close requires <id>, --id, or --session",
                            ),
                            elapsed_ms(started),
                        );
                    };
                    let url = format!("{ctl_url}/v1/sessions/{sid}");
                    (url.clone(), self.http.delete(&url))
                }
                "escalate" => {
                    let Some(sid) = args
                        .get("id")
                        .and_then(Value::as_str)
                        .or(req.session_id.as_deref())
                    else {
                        return CommandResponse::err(
                            VantaError::new(
                                ErrorCode::InvalidArgument,
                                "session escalate requires <id>, --id, or --session",
                            ),
                            elapsed_ms(started),
                        );
                    };
                    let url = format!("{ctl_url}/v1/sessions/{sid}/escalate");
                    (url.clone(), self.http.post(&url))
                }
                "takeover" | "read-only" | "read_only" | "hibernate" | "resume" => {
                    let Some(sid) = args
                        .get("id")
                        .and_then(Value::as_str)
                        .or(req.session_id.as_deref())
                    else {
                        return CommandResponse::err(
                            VantaError::new(
                                ErrorCode::InvalidArgument,
                                format!("session {action} requires <id>, --id, or --session"),
                            ),
                            elapsed_ms(started),
                        );
                    };
                    let url = format!("{ctl_url}/v1/sessions/{sid}/exec");
                    let mut exec_req = req.clone();
                    exec_req.session_id = Some(sid.to_owned());
                    (url.clone(), self.http.post(&url).json(&exec_req))
                }
                other => {
                    return CommandResponse::err(
                        VantaError::new(
                            ErrorCode::InvalidArgument,
                            format!("unsupported session action '{other}'"),
                        ),
                        elapsed_ms(started),
                    );
                }
            }
        } else {
            let sid = match &req.session_id {
                Some(sid) => sid.clone(),
                None => match self.resolve_remote_session(ctl_url, timeout).await {
                    Ok(sid) => sid,
                    Err(err) => return CommandResponse::err(err, elapsed_ms(started)),
                },
            };
            let url = format!("{ctl_url}/v1/sessions/{sid}/exec");
            let mut exec_req = req.clone();
            exec_req.session_id = Some(sid);
            (url.clone(), self.http.post(&url).json(&exec_req))
        };

        if let Some(token) = &self.api_token {
            builder = builder.bearer_auth(token);
        }

        let response = match builder.timeout(timeout).send().await {
            Ok(resp) => resp,
            Err(err) => {
                let code = if err.is_timeout() {
                    ErrorCode::Timeout
                } else {
                    ErrorCode::TransportFailed
                };
                return CommandResponse::err(
                    VantaError::with_detail(
                        code,
                        format!("remote vanta-ctl request to '{endpoint}' failed"),
                        err.to_string(),
                    ),
                    elapsed_ms(started),
                );
            }
        };

        let status = response.status();
        let body = match response.text().await {
            Ok(text) => text,
            Err(err) => {
                return CommandResponse::err(
                    VantaError::with_detail(
                        ErrorCode::TransportFailed,
                        "failed to read remote vanta-ctl response body",
                        err.to_string(),
                    ),
                    elapsed_ms(started),
                );
            }
        };

        if let Ok(cmd_resp) = serde_json::from_str::<CommandResponse>(&body) {
            return cmd_resp;
        }

        if !status.is_success() {
            return CommandResponse::err(
                VantaError::with_detail(
                    ErrorCode::TransportFailed,
                    format!("remote vanta-ctl returned HTTP {}", status.as_u16()),
                    body,
                ),
                elapsed_ms(started),
            );
        }

        let data_json = if serde_json::from_str::<Value>(&body).is_ok() {
            body
        } else {
            json!({ "raw": body }).to_string()
        };
        CommandResponse::ok(data_json, elapsed_ms(started))
    }

    async fn resolve_remote_session(
        &self,
        ctl_url: &str,
        timeout: Duration,
    ) -> Result<String, VantaError> {
        let list_url = format!("{ctl_url}/v1/sessions");
        let mut list_req = self.http.get(&list_url).timeout(timeout);
        if let Some(token) = &self.api_token {
            list_req = list_req.bearer_auth(token);
        }
        let list_resp = list_req.send().await.map_err(|err| {
            let code = if err.is_timeout() {
                ErrorCode::Timeout
            } else {
                ErrorCode::TransportFailed
            };
            VantaError::with_detail(
                code,
                format!("failed to list remote sessions at '{list_url}'"),
                err.to_string(),
            )
        })?;
        let list_status = list_resp.status();
        let list_body = list_resp.text().await.map_err(|err| {
            VantaError::with_detail(
                ErrorCode::TransportFailed,
                "failed to read remote session list response",
                err.to_string(),
            )
        })?;
        if !list_status.is_success() {
            return Err(VantaError::with_detail(
                ErrorCode::TransportFailed,
                format!(
                    "remote vanta-ctl rejected GET /v1/sessions (HTTP {})",
                    list_status.as_u16()
                ),
                list_body,
            ));
        }

        if let Ok(parsed) = serde_json::from_str::<Value>(&list_body)
            && let Some(sessions) = parsed.get("sessions").and_then(Value::as_array)
            && let Some(active_id) = sessions
                .iter()
                .filter(|s| {
                    !matches!(
                        s.get("state").and_then(Value::as_str),
                        Some("closed" | "closing" | "failed")
                    )
                })
                .max_by_key(|s| s.get("updated_at_ms").and_then(Value::as_i64).unwrap_or(0))
                .and_then(|s| s.get("id").and_then(Value::as_str))
        {
            return Ok(active_id.to_owned());
        }

        let mut create_req = self
            .http
            .post(&list_url)
            .json(&json!({ "engine": self.engine.as_str() }))
            .timeout(timeout);
        if let Some(token) = &self.api_token {
            create_req = create_req.bearer_auth(token);
        }
        let create_resp = create_req.send().await.map_err(|err| {
            let code = if err.is_timeout() {
                ErrorCode::Timeout
            } else {
                ErrorCode::TransportFailed
            };
            VantaError::with_detail(
                code,
                format!("failed to create remote session at '{list_url}'"),
                err.to_string(),
            )
        })?;
        let create_status = create_resp.status();
        let create_body = create_resp.text().await.map_err(|err| {
            VantaError::with_detail(
                ErrorCode::TransportFailed,
                "failed to read remote session creation response",
                err.to_string(),
            )
        })?;
        if !create_status.is_success() {
            return Err(VantaError::with_detail(
                ErrorCode::TransportFailed,
                format!(
                    "remote vanta-ctl rejected POST /v1/sessions (HTTP {})",
                    create_status.as_u16()
                ),
                create_body,
            ));
        }

        let created: Value = serde_json::from_str(&create_body).map_err(|err| {
            VantaError::with_detail(
                ErrorCode::TransportFailed,
                "invalid JSON from POST /v1/sessions",
                err.to_string(),
            )
        })?;
        created
            .get("session")
            .and_then(|s| s.get("id"))
            .and_then(Value::as_str)
            .or_else(|| created.get("id").and_then(Value::as_str))
            .map(str::to_owned)
            .ok_or_else(|| {
                VantaError::with_detail(
                    ErrorCode::TransportFailed,
                    "POST /v1/sessions response missing session id",
                    create_body,
                )
            })
    }

    async fn dispatch_local(
        &self,
        req: &CommandRequest,
        args: Value,
        started: Instant,
    ) -> CommandResponse {
        match req.command.as_str() {
            "fetch" => {
                let Some(url) = args.get("url").and_then(Value::as_str) else {
                    return CommandResponse::err(
                        VantaError::new(
                            ErrorCode::InvalidArgument,
                            "fetch requires string field 'url'",
                        ),
                        elapsed_ms(started),
                    );
                };
                let mut fetch_req = FetchRequest::get(url);
                if let Some(method) = args.get("method").and_then(Value::as_str) {
                    fetch_req.method = method.to_owned();
                }
                if let Some(body) = args.get("body").and_then(Value::as_str) {
                    fetch_req.body = Some(body.to_owned());
                }
                fetch_req.timeout_ms = req.timeout_ms;

                match Tier0Client::strict().fetch(fetch_req).await {
                    Ok(resp) => serialize_ok(&resp, started),
                    Err(err) => CommandResponse::err(err, elapsed_ms(started)),
                }
            }
            "doctor" => {
                let report = doctor::run_doctor(self.engine);
                serialize_ok(&report, started)
            }
            "commands" => serialize_ok(canonical_commands(), started),
            "flow" => match HbStore::open(&self.store_path) {
                Ok(store) => match store.list_flows() {
                    Ok(flows) => serialize_ok(&json!({ "flows": flows }), started),
                    Err(err) => CommandResponse::err(err, elapsed_ms(started)),
                },
                Err(err) => CommandResponse::err(err, elapsed_ms(started)),
            },
            "vps" => match HbStore::open(&self.store_path) {
                Ok(store) => match store.list_nodes() {
                    Ok(nodes) => serialize_ok(&json!({ "nodes": nodes }), started),
                    Err(err) => CommandResponse::err(err, elapsed_ms(started)),
                },
                Err(err) => CommandResponse::err(err, elapsed_ms(started)),
            },
            "session" => {
                let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
                match action {
                    "list" => match HbStore::open(&self.store_path) {
                        Ok(store) => match store.list_sessions() {
                            Ok(sessions) => serialize_ok(&json!({ "sessions": sessions }), started),
                            Err(err) => CommandResponse::err(err, elapsed_ms(started)),
                        },
                        Err(err) => CommandResponse::err(err, elapsed_ms(started)),
                    },
                    "info" => {
                        let Some(sid) = args
                            .get("id")
                            .and_then(Value::as_str)
                            .or(req.session_id.as_deref())
                        else {
                            return CommandResponse::err(
                                VantaError::new(
                                    ErrorCode::InvalidArgument,
                                    "session info requires --id or --session",
                                ),
                                elapsed_ms(started),
                            );
                        };
                        match HbStore::open(&self.store_path) {
                            Ok(store) => match store.get_session(sid) {
                                Ok(Some(session)) => serialize_ok(&session, started),
                                Ok(None) => CommandResponse::err(
                                    VantaError::new(
                                        ErrorCode::NotFound,
                                        format!("session '{sid}' not found"),
                                    ),
                                    elapsed_ms(started),
                                ),
                                Err(err) => CommandResponse::err(err, elapsed_ms(started)),
                            },
                            Err(err) => CommandResponse::err(err, elapsed_ms(started)),
                        }
                    }
                    _ => self.dispatch_local_node(req, started).await,
                }
            }
            _ => self.dispatch_local_node(req, started).await,
        }
    }

    async fn dispatch_local_node(&self, req: &CommandRequest, started: Instant) -> CommandResponse {
        let state = match daemon::ensure_local_node(
            &self.http,
            &self.local_state_path,
            self.engine,
            self.node_bin_override.as_deref(),
        )
        .await
        {
            Ok(state) => state,
            Err(err) => return CommandResponse::err(err, elapsed_ms(started)),
        };

        let endpoint = format!("http://{}/v1/exec", state.bind_addr);
        let timeout = Duration::from_millis(req.timeout_ms.max(1));

        let response = match self
            .http
            .post(&endpoint)
            .bearer_auth(&state.api_token)
            .json(req)
            .timeout(timeout)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                let code = if err.is_timeout() {
                    ErrorCode::Timeout
                } else {
                    ErrorCode::TransportFailed
                };
                return CommandResponse::err(
                    VantaError::with_detail(
                        code,
                        format!("local vanta-node request to '{endpoint}' failed"),
                        err.to_string(),
                    ),
                    elapsed_ms(started),
                );
            }
        };

        let status = response.status();
        let body = match response.text().await {
            Ok(text) => text,
            Err(err) => {
                return CommandResponse::err(
                    VantaError::with_detail(
                        ErrorCode::TransportFailed,
                        "failed to read local vanta-node response body",
                        err.to_string(),
                    ),
                    elapsed_ms(started),
                );
            }
        };

        if let Ok(cmd_resp) = serde_json::from_str::<CommandResponse>(&body) {
            return cmd_resp;
        }

        if !status.is_success() {
            return CommandResponse::err(
                VantaError::with_detail(
                    ErrorCode::TransportFailed,
                    format!("local vanta-node returned HTTP {}", status.as_u16()),
                    body,
                ),
                elapsed_ms(started),
            );
        }

        let data_json = if serde_json::from_str::<Value>(&body).is_ok() {
            body
        } else {
            json!({ "raw": body }).to_string()
        };
        CommandResponse::ok(data_json, elapsed_ms(started))
    }
}

#[async_trait]
impl McpCommandExecutor for HbCliExecutor {
    async fn execute(&self, req: CommandRequest) -> CommandResponse {
        self.execute_command(req).await
    }
}

impl ScriptExecutor for HbCliExecutor {
    fn execute(&mut self, command: &str, args_json: &str) -> CommandResponse {
        let req = CommandRequest {
            session_id: self.session_id.clone(),
            command: command.to_owned(),
            args_json: args_json.to_owned(),
            timeout_ms: self.timeout_ms,
        };

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.block_on(self.execute_command(req))
        } else {
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt.block_on(self.execute_command(req)),
                Err(err) => CommandResponse::err(
                    VantaError::with_detail(
                        ErrorCode::Internal,
                        "failed to build runtime for script command execution",
                        err.to_string(),
                    ),
                    0,
                ),
            }
        }
    }
}

fn serialize_ok<T: serde::Serialize + ?Sized>(value: &T, started: Instant) -> CommandResponse {
    match serde_json::to_string(value) {
        Ok(json) => CommandResponse::ok(json, elapsed_ms(started)),
        Err(err) => CommandResponse::err(
            VantaError::with_detail(
                ErrorCode::Internal,
                "failed to serialize command response",
                err.to_string(),
            ),
            elapsed_ms(started),
        ),
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}
