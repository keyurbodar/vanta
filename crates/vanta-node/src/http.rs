use crate::config::NodeConfig;
use crate::control_bridge::UnifiedControl;
use crate::node_commands::RecordingStart;
use crate::rtc::serve_rtc_socket;
use crate::runtime::NodeRuntime;
use crate::script_exec::NodeScriptExecutor;
use crate::stream::serve_stream_socket;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{ConnectInfo, Path, Query, RawQuery, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use vanta_policy::NetworkEgressPolicy;
use vanta_proto::{CommandRequest, ErrorCode, VantaError};
use vanta_script::{BatchPlan, ScriptLimits, run_batch, run_script};
use vanta_viewer::{is_embed_origin_allowed, parse_read_only_query, render_viewer_html};

pub fn build_router(runtime: NodeRuntime) -> Router {
    let api_v1 = Router::new()
        .route("/v1/control", get(get_control))
        .route("/v1/control/takeover", post(post_control_takeover))
        .route("/v1/control/release", post(post_control_release))
        .route(
            "/v1/control/lock-readonly",
            post(post_control_lock_readonly),
        )
        .route("/v1/fs/list", get(fs_list))
        .route("/v1/fs/read", get(fs_read))
        .route("/v1/fs/write", post(fs_write))
        .route("/v1/fs/mkdir", post(fs_mkdir))
        .route("/v1/fs/delete", delete(fs_delete))
        .route("/v1/fs/move", post(fs_move))
        .route("/v1/fs/zip", post(fs_zip))
        .route("/v1/fs/unzip", post(fs_unzip))
        .route("/v1/process/exec", post(process_exec))
        .route("/v1/process/spawn", post(process_spawn))
        .route("/v1/process/{id}", get(process_status))
        .route("/v1/process/{id}/kill", post(process_kill))
        .route("/v1/process/{id}/output", get(process_output))
        .route("/v1/recordings/start", post(recordings_start))
        .route("/v1/recordings/{id}/stop", post(recordings_stop))
        .route("/v1/recordings", get(recordings_list))
        .route("/v1/exec", post(exec_command))
        .route("/v1/script", post(exec_script))
        .route("/v1/batch", post(exec_batch))
        .route("/v1/map", post(post_map))
        .route("/v1/scrape", post(post_scrape))
        .route("/v1/crawl", post(post_crawl))
        .route("/v1/pdf", post(post_stateless_pdf))
        .route("/v1/screenshot", post(post_stateless_screenshot))
        .route("/v1/observe", post(post_observe))
        .route("/v1/act", post(post_act))
        .route("/v1/extract", post(post_extract))
        .route(
            "/v1/network/egress-policy",
            get(get_egress_policy).put(put_egress_policy),
        )
        .route_layer(middleware::from_fn_with_state(
            runtime.clone(),
            require_node_api_auth,
        ));

    let live_view = Router::new()
        .route("/s/{id}", get(get_live_view))
        .route("/s/{id}/rtc", get(get_live_view_rtc))
        .route("/s/{id}/stream", get(get_live_view_stream))
        .route("/s/{id}/ws", get(get_live_view_stream))
        .route_layer(middleware::from_fn_with_state(
            runtime.clone(),
            require_viewer_access,
        ));

    Router::new()
        .route("/healthz", get(healthz))
        .route("/metrics", get(metrics))
        .merge(live_view)
        .merge(api_v1)
        .with_state(runtime)
}

async fn require_node_api_auth(
    State(runtime): State<NodeRuntime>,
    req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    check_api_access(runtime.config(), &req)?;
    Ok(next.run(req).await)
}

pub(crate) fn check_api_access(config: &NodeConfig, req: &Request) -> Result<(), VantaError> {
    if let Some(expected) = config.api_token.as_deref()
        && !expected.is_empty()
    {
        let provided = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| {
                s.strip_prefix("Bearer ")
                    .or_else(|| s.strip_prefix("bearer "))
            });
        let authorized = provided.is_some_and(|tok| ct_eq(tok.as_bytes(), expected.as_bytes()));
        if !authorized {
            return Err(VantaError::new(
                ErrorCode::AuthFailed,
                "missing or invalid Bearer API token",
            ));
        }
        return Ok(());
    }

    check_local(req)?;

    check_origin(config, req.headers())
}

async fn require_viewer_access(
    State(runtime): State<NodeRuntime>,
    req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let config = runtime.config();
    check_origin(config, req.headers())?;
    if config.jwt_secret.as_deref().is_none_or(str::is_empty) {
        check_local(&req)?;
    }
    Ok(next.run(req).await)
}

fn check_local(req: &Request) -> Result<(), VantaError> {
    let refuse = |why| Err(VantaError::new(ErrorCode::AuthFailed, why));
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>();
    if !peer.is_some_and(|ConnectInfo(peer)| peer.ip().to_canonical().is_loopback()) {
        return refuse("only local clients are served without credentials configured");
    }
    let host = req
        .headers()
        .get(header::HOST)
        .map(|host| host.to_str().unwrap_or_default())
        .or_else(|| req.uri().authority().map(|authority| authority.as_str()));
    if !host.is_some_and(is_loopback_authority) {
        return refuse("only loopback hosts are served without credentials configured");
    }
    Ok(())
}

fn is_loopback_authority(authority: &str) -> bool {
    let host = match authority.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or_default(),
        None => authority.split(':').next().unwrap_or_default(),
    };
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn check_origin(config: &NodeConfig, headers: &HeaderMap) -> Result<(), VantaError> {
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    for origin in headers.get_all(header::ORIGIN) {
        let origin = origin.to_str().unwrap_or_default();
        if !is_origin_allowed(origin, host, &config.allow_origins) {
            return Err(VantaError::new(
                ErrorCode::PolicyDenied,
                "this origin may not use the node",
            ));
        }
    }
    Ok(())
}

fn is_origin_allowed(origin: &str, host: Option<&str>, allowlist: &[String]) -> bool {
    let authority = origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"));
    let Some(authority) = authority else {
        return false;
    };
    if host.is_some_and(|host| authority.eq_ignore_ascii_case(host)) {
        return true;
    }
    if allowlist.is_empty() {
        return is_loopback_authority(authority) && is_embed_origin_allowed(origin, &[]);
    }
    is_embed_origin_allowed(origin, allowlist)
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, VantaError> {
    tokio::task::spawn_blocking(work).await.map_err(|error| {
        VantaError::with_detail(ErrorCode::Internal, "worker task failed", error.to_string())
    })
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[derive(Debug)]
pub struct ApiError(pub VantaError);

impl From<VantaError> for ApiError {
    fn from(err: VantaError) -> Self {
        Self(err)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = match self.0.code {
            ErrorCode::InvalidArgument => StatusCode::BAD_REQUEST,
            ErrorCode::AuthFailed => StatusCode::UNAUTHORIZED,
            ErrorCode::PolicyDenied | ErrorCode::ReadOnlyViolation | ErrorCode::SsrfBlocked => {
                StatusCode::FORBIDDEN
            }
            ErrorCode::NotFound => StatusCode::NOT_FOUND,
            ErrorCode::Timeout => StatusCode::REQUEST_TIMEOUT,
            ErrorCode::AlreadyExists
            | ErrorCode::HumanTakeoverActive
            | ErrorCode::LeaseConflict => StatusCode::CONFLICT,
            ErrorCode::LimitExceeded => StatusCode::TOO_MANY_REQUESTS,
            ErrorCode::UnsupportedByEngine => StatusCode::NOT_IMPLEMENTED,
            ErrorCode::NotReady => StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::TargetCrashed | ErrorCode::TransportFailed | ErrorCode::Internal => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
        };
        (status, Json(self.0)).into_response()
    }
}

type ApiResult<T> = Result<T, ApiError>;

async fn healthz(State(runtime): State<NodeRuntime>) -> ApiResult<impl IntoResponse> {
    let health = blocking(move || runtime.health()).await?;
    let status = if health.ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    Ok((status, Json(health)))
}

async fn metrics(State(runtime): State<NodeRuntime>) -> Response {
    let body = runtime.telemetry().snapshot_prometheus_text();
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
    );
    (StatusCode::OK, headers, body).into_response()
}

#[derive(Debug, Deserialize)]
struct ControlQuery {
    #[serde(default)]
    session_id: Option<String>,
}

fn control_of(
    runtime: &NodeRuntime,
    query: &ControlQuery,
) -> Result<Arc<UnifiedControl>, VantaError> {
    match query.session_id.as_deref().filter(|id| !id.is_empty()) {
        Some(id) => Ok(runtime.control(id)),
        None if runtime.browsers().session_count() > 1 => Err(VantaError::new(
            ErrorCode::InvalidArgument,
            "several sessions are running; name one with ?session_id=",
        )),
        None => Ok(runtime.default_control()),
    }
}

async fn get_control(
    State(runtime): State<NodeRuntime>,
    Query(query): Query<ControlQuery>,
) -> ApiResult<impl IntoResponse> {
    Ok(Json(control_of(&runtime, &query)?.snapshot()))
}

async fn post_control_takeover(
    State(runtime): State<NodeRuntime>,
    Query(query): Query<ControlQuery>,
) -> ApiResult<impl IntoResponse> {
    let snap = control_of(&runtime, &query)?.take_over().await?;
    Ok(Json(snap))
}

async fn post_control_release(
    State(runtime): State<NodeRuntime>,
    Query(query): Query<ControlQuery>,
) -> ApiResult<impl IntoResponse> {
    let snap = control_of(&runtime, &query)?.release_human_control()?;
    Ok(Json(snap))
}

async fn post_control_lock_readonly(
    State(runtime): State<NodeRuntime>,
    Query(query): Query<ControlQuery>,
) -> impl IntoResponse {
    match query.session_id.as_deref().filter(|id| !id.is_empty()) {
        Some(id) => Json(runtime.lock_session_read_only(id)),
        None => {
            runtime.lock_all_read_only();
            Json(runtime.default_control().snapshot())
        }
    }
}

fn extract_token<'a>(raw_query: Option<&'a str>, headers: &'a HeaderMap) -> Option<String> {
    if let Some(q) = raw_query {
        for pair in q.split('&') {
            if let Some((k, v)) = pair.split_once('=')
                && (k == "t" || k == "token")
                && !v.is_empty()
            {
                return Some(v.to_string());
            }
        }
    }
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn resolve_viewer_read_only(
    runtime: &NodeRuntime,
    session_id: &str,
    raw_query: Option<&str>,
    headers: &HeaderMap,
) -> Result<bool, VantaError> {
    let token = extract_token(raw_query, headers);
    let verified = runtime.verify_viewer_token(session_id, token.as_deref())?;
    let token_ro = verified.as_ref().is_some_and(|t| t.is_read_only());
    let query_ro = raw_query.is_some_and(parse_read_only_query);
    let gate_ro = runtime.control(session_id).is_read_only();
    Ok(token_ro || query_ro || gate_ro)
}

async fn get_live_view(
    State(runtime): State<NodeRuntime>,
    Path(id): Path<String>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
) -> ApiResult<impl IntoResponse> {
    let read_only = resolve_viewer_read_only(&runtime, &id, raw_query.as_deref(), &headers)?;
    let (render_mode, engine) = runtime
        .browsers()
        .kind_of(&runtime.canonical_session_id(&id))
        .unwrap_or((runtime.config().render_mode, runtime.config().engine));
    let html = render_viewer_html(render_mode, engine, read_only);

    let headers = [
        (header::CACHE_CONTROL, "no-store"),
        (header::REFERRER_POLICY, "no-referrer"),
    ];
    Ok((headers, Html(html)))
}

async fn get_live_view_rtc(
    State(runtime): State<NodeRuntime>,
    Path(id): Path<String>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> ApiResult<Response> {
    let read_only = resolve_viewer_read_only(&runtime, &id, raw_query.as_deref(), &headers)?;
    let view = runtime.display_view(&id)?;
    Ok(ws
        .on_upgrade(move |socket| serve_rtc_socket(runtime, id, view, socket, read_only))
        .into_response())
}

async fn get_live_view_stream(
    State(runtime): State<NodeRuntime>,
    Path(id): Path<String>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> ApiResult<Response> {
    let read_only = resolve_viewer_read_only(&runtime, &id, raw_query.as_deref(), &headers)?;
    Ok(ws
        .on_upgrade(move |socket| serve_stream_socket(runtime, id, socket, read_only))
        .into_response())
}

#[derive(Debug, Deserialize)]
struct FsPathQuery {
    #[serde(default)]
    path: String,
    #[serde(default)]
    recursive: bool,
}

#[derive(Debug, Serialize)]
struct FsReadResponse {
    path: String,
    content: String,
    content_base64: String,
    size_bytes: usize,
}

#[derive(Debug, Deserialize)]
struct FsWriteRequest {
    path: String,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    content_base64: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FsMkdirRequest {
    path: String,
    #[serde(default = "default_true")]
    recursive: bool,
}

#[derive(Debug, Deserialize)]
struct FsMoveRequest {
    from: String,
    to: String,
}

#[derive(Debug, Deserialize)]
struct FsZipRequest {
    src_dir: String,
    dest_zip: String,
}

#[derive(Debug, Deserialize)]
struct FsUnzipRequest {
    src_zip: String,
    dest_dir: String,
}

fn default_true() -> bool {
    true
}

async fn fs_list(
    State(runtime): State<NodeRuntime>,
    Query(query): Query<FsPathQuery>,
) -> ApiResult<impl IntoResponse> {
    let entries = blocking(move || runtime.fs().list(&query.path)).await??;
    Ok(Json(json!({ "entries": entries })))
}

async fn fs_read(
    State(runtime): State<NodeRuntime>,
    Query(query): Query<FsPathQuery>,
) -> ApiResult<impl IntoResponse> {
    let read = blocking(move || {
        let bytes = runtime.fs().read(&query.path)?;
        Ok::<_, VantaError>(FsReadResponse {
            path: query.path,
            content: String::from_utf8_lossy(&bytes).into_owned(),
            content_base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
            size_bytes: bytes.len(),
        })
    });
    Ok(Json(read.await??))
}

async fn fs_write(
    State(runtime): State<NodeRuntime>,
    Json(req): Json<FsWriteRequest>,
) -> ApiResult<impl IntoResponse> {
    let write = blocking(move || {
        let bytes = if let Some(b64) = req.content_base64 {
            base64::engine::general_purpose::STANDARD
                .decode(b64.as_bytes())
                .map_err(|err| {
                    VantaError::with_detail(
                        ErrorCode::InvalidArgument,
                        "invalid content_base64 payload",
                        err.to_string(),
                    )
                })?
        } else if let Some(text) = req.content {
            text.into_bytes()
        } else {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "either 'content' or 'content_base64' must be provided",
            ));
        };
        runtime.fs().write(&req.path, &bytes)
    });
    Ok(Json(write.await??))
}

async fn fs_mkdir(
    State(runtime): State<NodeRuntime>,
    Json(req): Json<FsMkdirRequest>,
) -> ApiResult<impl IntoResponse> {
    let entry = blocking(move || runtime.fs().mkdir(&req.path, req.recursive)).await??;
    Ok(Json(entry))
}

async fn fs_delete(
    State(runtime): State<NodeRuntime>,
    Query(query): Query<FsPathQuery>,
) -> ApiResult<impl IntoResponse> {
    let path = query.path.clone();
    blocking(move || runtime.fs().delete(&query.path, query.recursive)).await??;
    Ok(Json(json!({ "deleted": true, "path": path })))
}

async fn fs_move(
    State(runtime): State<NodeRuntime>,
    Json(req): Json<FsMoveRequest>,
) -> ApiResult<impl IntoResponse> {
    let entry = blocking(move || runtime.fs().move_path(&req.from, &req.to)).await??;
    Ok(Json(entry))
}

async fn fs_zip(
    State(runtime): State<NodeRuntime>,
    Json(req): Json<FsZipRequest>,
) -> ApiResult<impl IntoResponse> {
    let entry = blocking(move || runtime.fs().zip_dir(&req.src_dir, &req.dest_zip)).await??;
    Ok(Json(entry))
}

async fn fs_unzip(
    State(runtime): State<NodeRuntime>,
    Json(req): Json<FsUnzipRequest>,
) -> ApiResult<impl IntoResponse> {
    let extracted =
        blocking(move || runtime.fs().unzip_archive(&req.src_zip, &req.dest_dir)).await??;
    Ok(Json(json!({ "extracted": extracted })))
}

#[derive(Debug, Deserialize)]
struct ProcessExecRequest {
    cmd: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    cwd: String,
    #[serde(default = "default_exec_timeout_ms")]
    timeout_ms: u64,
}

#[derive(Debug, Deserialize)]
struct ProcessSpawnRequest {
    cmd: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    cwd: String,
}

fn default_exec_timeout_ms() -> u64 {
    30_000
}

async fn process_exec(
    State(runtime): State<NodeRuntime>,
    Json(req): Json<ProcessExecRequest>,
) -> ApiResult<impl IntoResponse> {
    let output = runtime
        .process_runner()
        .exec(&req.cmd, &req.args, &req.env, &req.cwd, req.timeout_ms)
        .await?;
    Ok(Json(output))
}

async fn process_spawn(
    State(runtime): State<NodeRuntime>,
    Json(req): Json<ProcessSpawnRequest>,
) -> ApiResult<impl IntoResponse> {
    let info = runtime
        .process_runner()
        .spawn(&req.cmd, &req.args, &req.env, &req.cwd)
        .await?;
    Ok(Json(info))
}

async fn process_status(
    State(runtime): State<NodeRuntime>,
    Path(id): Path<String>,
) -> ApiResult<impl IntoResponse> {
    let info = runtime.process_runner().status(&id)?;
    Ok(Json(info))
}

async fn process_kill(
    State(runtime): State<NodeRuntime>,
    Path(id): Path<String>,
) -> ApiResult<impl IntoResponse> {
    let info = runtime.process_runner().kill(&id).await?;
    Ok(Json(info))
}

async fn process_output(
    State(runtime): State<NodeRuntime>,
    Path(id): Path<String>,
) -> ApiResult<impl IntoResponse> {
    let chunk = runtime.process_runner().read_output(&id)?;
    Ok(Json(chunk))
}

async fn recordings_start(
    State(runtime): State<NodeRuntime>,
    Json(request): Json<RecordingStart>,
) -> ApiResult<impl IntoResponse> {
    Ok(Json(runtime.start_recording(request).await?))
}

async fn recordings_stop(
    State(runtime): State<NodeRuntime>,
    Path(id): Path<String>,
) -> ApiResult<impl IntoResponse> {
    let info = runtime.recordings().stop(&id).await?;
    Ok(Json(info))
}

async fn recordings_list(State(runtime): State<NodeRuntime>) -> impl IntoResponse {
    let recordings = runtime.recordings().list();
    Json(json!({ "recordings": recordings }))
}

#[derive(Debug, Deserialize)]
struct ScriptRequest {
    source: String,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    max_instructions: Option<u64>,
    #[serde(default)]
    max_memory_bytes: Option<usize>,
    #[serde(default)]
    max_tool_calls: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct BatchRequest {
    #[serde(flatten)]
    plan_input: BatchPlanInput,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    max_tool_calls: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum BatchPlanInput {
    Wrapped { plan: BatchPlan },
    Steps { steps: Vec<vanta_script::BatchStep> },
}

async fn exec_command(
    State(runtime): State<NodeRuntime>,
    Json(req): Json<CommandRequest>,
) -> impl IntoResponse {
    let resp = runtime.execute_command(req).await;
    Json(resp)
}

async fn exec_script(
    State(runtime): State<NodeRuntime>,
    Json(req): Json<ScriptRequest>,
) -> ApiResult<impl IntoResponse> {
    let mut limits = ScriptLimits::default();
    if let Some(v) = req.max_instructions {
        limits.max_instructions = v;
    }
    if let Some(v) = req.max_memory_bytes {
        limits.max_memory_bytes = v;
    }
    if let Some(v) = req.max_tool_calls {
        limits.max_tool_calls = v;
    }

    let source = req.source;
    let session_id = req.session_id;
    let result = tokio::task::spawn_blocking(move || {
        let mut executor = NodeScriptExecutor::new(runtime, session_id);
        run_script(&source, &limits, &mut executor)
    })
    .await
    .map_err(|err| {
        VantaError::with_detail(
            ErrorCode::Internal,
            "script worker task failed",
            err.to_string(),
        )
    })?;

    Ok(Json(result))
}

async fn exec_batch(
    State(runtime): State<NodeRuntime>,
    Json(req): Json<BatchRequest>,
) -> ApiResult<impl IntoResponse> {
    let plan = match req.plan_input {
        BatchPlanInput::Wrapped { plan } => plan,
        BatchPlanInput::Steps { steps } => BatchPlan { steps },
    };
    let mut limits = ScriptLimits::default();
    if let Some(v) = req.max_tool_calls {
        limits.max_tool_calls = v;
    }

    let session_id = req.session_id;
    let result = tokio::task::spawn_blocking(move || {
        let mut executor = NodeScriptExecutor::new(runtime, session_id);
        run_batch(&plan, &limits, &mut executor)
    })
    .await
    .map_err(|err| {
        VantaError::with_detail(
            ErrorCode::Internal,
            "batch worker task failed",
            err.to_string(),
        )
    })?;

    Ok(Json(result))
}

async fn get_egress_policy(State(runtime): State<NodeRuntime>) -> impl IntoResponse {
    Json(runtime.egress_policy())
}

async fn put_egress_policy(
    State(runtime): State<NodeRuntime>,
    Json(policy): Json<NetworkEgressPolicy>,
) -> impl IntoResponse {
    let updated = runtime.set_egress_policy(policy);
    Json(updated)
}

#[derive(Deserialize)]
struct MapReq {
    url: String,
    #[serde(flatten)]
    options: vanta_crawl::MapOptions,
}

async fn post_map(
    State(runtime): State<NodeRuntime>,
    Json(req): Json<MapReq>,
) -> ApiResult<impl IntoResponse> {
    let policy = runtime.egress_gate().policy().clone();
    let res = vanta_crawl::map_site(&policy, &req.url, req.options).await?;
    Ok(Json(res))
}

#[derive(Deserialize)]
struct ScrapeReq {
    url: String,
    #[serde(default = "default_true")]
    auto_escalate: bool,
    #[serde(flatten)]
    options: vanta_crawl::ScrapeOptions,
}

async fn post_scrape(
    State(runtime): State<NodeRuntime>,
    Json(req): Json<ScrapeReq>,
) -> ApiResult<impl IntoResponse> {
    let policy = runtime.egress_gate().policy().clone();
    let res = vanta_crawl::scrape_url(&policy, &req.url, req.options.clone()).await?;
    if res.needs_browser && req.auto_escalate {
        let sid = format!("_scrape_{}", std::process::id());
        let open_req = CommandRequest {
            session_id: Some(sid.clone()),
            command: "open".to_owned(),
            args_json: json!({ "url": req.url }).to_string(),
            timeout_ms: req.options.timeout_ms.max(15_000),
        };
        if runtime.execute_command(open_req).await.ok {
            let eval_req = CommandRequest {
                session_id: Some(sid),
                command: "eval".to_owned(),
                args_json: json!({ "expression": "document.documentElement.outerHTML" })
                    .to_string(),
                timeout_ms: 10_000,
            };
            let ev = runtime.execute_command(eval_req).await;
            if ev.ok
                && let Ok(val) = serde_json::from_str::<serde_json::Value>(&ev.data_json)
                && let Some(html) = val["value"].as_str()
            {
                let mut rendered = vanta_crawl::extract_from_html(
                    &req.url,
                    html,
                    req.options.include_html,
                    req.options.include_links,
                );
                rendered.needs_browser = false;
                return Ok(Json(rendered));
            }
        }
    }
    Ok(Json(res))
}

#[derive(Deserialize)]
struct StatelessUrlReq {
    url: String,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    full_page: bool,
}

async fn post_stateless_pdf(
    State(runtime): State<NodeRuntime>,
    Json(req): Json<StatelessUrlReq>,
) -> ApiResult<impl IntoResponse> {
    let sid = req.session_id.unwrap_or_else(|| "_stateless".to_owned());
    let open = runtime
        .execute_command(CommandRequest {
            session_id: Some(sid.clone()),
            command: "open".to_owned(),
            args_json: json!({ "url": req.url }).to_string(),
            timeout_ms: 30_000,
        })
        .await;
    if !open.ok {
        return Err(ApiError(open.error.unwrap_or_else(|| {
            VantaError::new(ErrorCode::Internal, "open failed for /v1/pdf")
        })));
    }
    let pdf = runtime
        .execute_command(CommandRequest {
            session_id: Some(sid),
            command: "pdf".to_owned(),
            args_json: "{}".to_owned(),
            timeout_ms: 30_000,
        })
        .await;
    if !pdf.ok {
        return Err(ApiError(pdf.error.unwrap_or_else(|| {
            VantaError::new(ErrorCode::Internal, "pdf render failed")
        })));
    }
    let body: serde_json::Value =
        serde_json::from_str(&pdf.data_json).unwrap_or_else(|_| json!({}));
    Ok(Json(body))
}

async fn post_stateless_screenshot(
    State(runtime): State<NodeRuntime>,
    Json(req): Json<StatelessUrlReq>,
) -> ApiResult<impl IntoResponse> {
    let sid = req.session_id.unwrap_or_else(|| "_stateless".to_owned());
    let open = runtime
        .execute_command(CommandRequest {
            session_id: Some(sid.clone()),
            command: "open".to_owned(),
            args_json: json!({ "url": req.url }).to_string(),
            timeout_ms: 30_000,
        })
        .await;
    if !open.ok {
        return Err(ApiError(open.error.unwrap_or_else(|| {
            VantaError::new(ErrorCode::Internal, "open failed for /v1/screenshot")
        })));
    }
    let shot = runtime
        .execute_command(CommandRequest {
            session_id: Some(sid),
            command: "screenshot".to_owned(),
            args_json: json!({ "full_page": req.full_page }).to_string(),
            timeout_ms: 30_000,
        })
        .await;
    if !shot.ok {
        return Err(ApiError(shot.error.unwrap_or_else(|| {
            VantaError::new(ErrorCode::Internal, "screenshot failed")
        })));
    }
    let body: serde_json::Value =
        serde_json::from_str(&shot.data_json).unwrap_or_else(|_| json!({}));
    Ok(Json(body))
}

#[derive(Deserialize)]
struct ObserveReq {
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    instruction: Option<String>,
}

async fn post_observe(
    State(runtime): State<NodeRuntime>,
    Json(req): Json<ObserveReq>,
) -> ApiResult<impl IntoResponse> {
    let snap = runtime
        .execute_command(CommandRequest {
            session_id: req.session_id,
            command: "snapshot".to_owned(),
            args_json: json!({ "interactive": true, "compact": true }).to_string(),
            timeout_ms: 15_000,
        })
        .await;
    if !snap.ok {
        return Err(ApiError(snap.error.unwrap_or_else(|| {
            VantaError::new(ErrorCode::Internal, "observe snapshot failed")
        })));
    }
    let data: serde_json::Value =
        serde_json::from_str(&snap.data_json).unwrap_or_else(|_| json!({}));
    let text = data["snapshot"].as_str().unwrap_or_default();
    let needle = req
        .instruction
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mut actions = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(ref_id) = extract_snapshot_ref(trimmed)
            && (needle.is_empty() || trimmed.to_ascii_lowercase().contains(&needle))
        {
            let method = if trimmed.contains("textbox") || trimmed.contains("searchbox") {
                "fill"
            } else {
                "click"
            };
            actions.push(json!({
                "ref": ref_id,
                "selector": ref_id,
                "method": method,
                "description": trimmed,
            }));
        }
    }
    Ok(Json(json!({ "actions": actions, "count": actions.len() })))
}

#[derive(Deserialize)]
struct ActReq {
    #[serde(default)]
    session_id: Option<String>,
    instruction: String,
    #[serde(default)]
    value: Option<String>,
}

async fn post_act(
    State(runtime): State<NodeRuntime>,
    Json(req): Json<ActReq>,
) -> ApiResult<impl IntoResponse> {
    let lower = req.instruction.trim().to_ascii_lowercase();
    let (method, target_query) = if let Some(rest) = lower.strip_prefix("click ") {
        ("click", rest.trim())
    } else if let Some(rest) = lower.strip_prefix("fill ") {
        ("fill", rest.trim())
    } else if let Some(rest) = lower.strip_prefix("type ") {
        ("fill", rest.trim())
    } else if req.value.is_some() {
        ("fill", lower.as_str())
    } else {
        ("click", lower.as_str())
    };

    let snap = runtime
        .execute_command(CommandRequest {
            session_id: req.session_id.clone(),
            command: "snapshot".to_owned(),
            args_json: json!({ "interactive": true, "compact": true }).to_string(),
            timeout_ms: 15_000,
        })
        .await;
    if !snap.ok {
        return Err(ApiError(snap.error.unwrap_or_else(|| {
            VantaError::new(ErrorCode::Internal, "act snapshot failed")
        })));
    }
    let data: serde_json::Value =
        serde_json::from_str(&snap.data_json).unwrap_or_else(|_| json!({}));
    let text = data["snapshot"].as_str().unwrap_or_default();

    let terms: Vec<&str> = target_query
        .split_whitespace()
        .filter(|w| {
            w.len() >= 2 && !matches!(*w, "the" | "button" | "link" | "input" | "on" | "to")
        })
        .collect();
    let mut best: Option<(usize, String, String)> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        let Some(ref_id) = extract_snapshot_ref(trimmed).map(str::to_owned) else {
            continue;
        };
        let line_low = trimmed.to_ascii_lowercase();
        let mut score = 0usize;
        if line_low.contains(target_query) {
            score += 10;
        }
        for term in &terms {
            if line_low.contains(term) {
                score += 3;
            }
        }
        if method == "fill" && (line_low.contains("textbox") || line_low.contains("searchbox")) {
            score += 2;
        }
        if score > 0 && best.as_ref().is_none_or(|(b, _, _)| score > *b) {
            best = Some((score, ref_id, trimmed.to_owned()));
        }
    }

    let Some((_, ref_id, matched_desc)) = best else {
        return Err(ApiError(VantaError::new(
            ErrorCode::NotFound,
            format!("could not resolve act instruction '{}'", req.instruction),
        )));
    };

    let args_json = if method == "fill" {
        json!({ "selector": ref_id, "value": req.value.unwrap_or_default() }).to_string()
    } else {
        json!({ "selector": ref_id }).to_string()
    };
    let exec = runtime
        .execute_command(CommandRequest {
            session_id: req.session_id,
            command: method.to_owned(),
            args_json,
            timeout_ms: 15_000,
        })
        .await;
    if !exec.ok {
        return Err(ApiError(exec.error.unwrap_or_else(|| {
            VantaError::new(ErrorCode::Internal, "act execution failed")
        })));
    }
    Ok(Json(json!({
        "ok": true,
        "method": method,
        "ref": ref_id,
        "matched": matched_desc,
    })))
}

#[derive(Deserialize)]
struct ExtractReq {
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    include_links: bool,
}

async fn post_extract(
    State(runtime): State<NodeRuntime>,
    Json(req): Json<ExtractReq>,
) -> ApiResult<impl IntoResponse> {
    let ev = runtime
        .execute_command(CommandRequest {
            session_id: req.session_id,
            command: "eval".to_owned(),
            args_json: json!({
                "expression": "JSON.stringify({ url: location.href, html: document.documentElement.outerHTML })"
            })
            .to_string(),
            timeout_ms: 15_000,
        })
        .await;
    if !ev.ok {
        return Err(ApiError(ev.error.unwrap_or_else(|| {
            VantaError::new(ErrorCode::Internal, "extract eval failed")
        })));
    }
    let val: serde_json::Value = serde_json::from_str(&ev.data_json).unwrap_or_else(|_| json!({}));
    let inner_str = val["value"].as_str().unwrap_or("{}");
    let inner: serde_json::Value = serde_json::from_str(inner_str).unwrap_or_else(|_| json!({}));
    let url = inner["url"].as_str().unwrap_or("https://localhost/");
    let html = inner["html"].as_str().unwrap_or("");
    let extracted = vanta_crawl::extract_from_html(url, html, false, req.include_links);
    Ok(Json(extracted))
}

fn extract_snapshot_ref(line: &str) -> Option<&str> {
    if let Some(idx) = line.find("[ref=@e") {
        let start = idx + "[ref=".len();
        let end = line[start..].find(']')?;
        return Some(&line[start..start + end]);
    }
    if let Some(idx) = line.find("[@e") {
        let start = idx + 1;
        let end = line[start..].find(']')?;
        return Some(&line[start..start + end]);
    }
    None
}

#[derive(Deserialize)]
struct CrawlReq {
    url: String,
    #[serde(flatten)]
    options: vanta_crawl::CrawlOptions,
}

async fn post_crawl(
    State(runtime): State<NodeRuntime>,
    Json(req): Json<CrawlReq>,
) -> ApiResult<impl IntoResponse> {
    let policy = Arc::new(runtime.egress_gate().policy().clone());
    let res = vanta_crawl::crawl_site(policy, &req.url, req.options).await?;
    Ok(Json(res))
}
