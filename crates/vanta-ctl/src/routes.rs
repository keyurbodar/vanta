use crate::ControlPlane;
use crate::auth::require_api_access;
use crate::control::now_ms;
use crate::error::{ApiError, invalid, status_for};
use crate::escalation::EscalatedSession;
use crate::live_view::{live_view, live_view_rtc, live_view_stream};
use crate::nodes::{BootstrapRequest, BootstrapScript, NodeHeartbeatRequest, RegisterNodeRequest};
use crate::profiles::{LeaseRequest, PutProfileRequest};
use crate::sessions::{CreateSessionRequest, SessionView, is_live, redacted};
use axum::body::Bytes;
use axum::extract::{FromRequest, Path, Query, Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router, middleware};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use std::sync::Arc;
use vanta_flow_core::FlowSpec;
use vanta_mcp::{McpCommandExecutor, streamable_http_service};
use vanta_proto::{CommandRequest, SessionState};
use vanta_store::{NodeRecord, ProfileMeta, SessionRecord};

type Ctl = State<Arc<ControlPlane>>;
type ApiResult<T> = Result<T, ApiError>;

pub fn router(ctl: Arc<ControlPlane>) -> Router {
    let api = Router::new()
        .route("/v1/sessions", get(list_sessions).post(create_session))
        .route("/v1/sessions/{id}", get(get_session).delete(close_session))
        .route("/v1/sessions/{id}/exec", post(exec))
        .route("/v1/sessions/{id}/escalate", post(escalate_session))
        .route("/v1/nodes", get(list_nodes))
        .route("/v1/nodes/register", post(register_node))
        .route("/v1/nodes/bootstrap-script", post(bootstrap_script))
        .route("/v1/bootstrap/vanta-node", get(download_vanta_node_binary))
        .route("/v1/nodes/{id}", delete(remove_node))
        .route("/v1/nodes/{id}/heartbeat", post(heartbeat))
        .route("/v1/profiles", get(list_profiles))
        .route(
            "/v1/profiles/{name}",
            put(put_profile).delete(delete_profile),
        )
        .route("/v1/profiles/{name}/lease", post(lease_profile))
        .route("/v1/flows", get(list_flows).post(save_flow))
        .route("/v1/flows/{name}", get(get_flow).delete(delete_flow))
        .route_service("/mcp", streamable_http_service(ctl.clone()))
        .route_layer(middleware::from_fn_with_state(
            ctl.clone(),
            require_api_access,
        ));
    Router::new()
        .route("/healthz", get(healthz))
        .route("/metrics", get(metrics))
        .route("/s/{id}", get(live_view))
        .route("/s/{id}/rtc", get(live_view_rtc))
        .route("/s/{id}/stream", get(live_view_stream))
        .merge(api)
        .with_state(ctl)
}

struct Body<T>(T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for Body<T> {
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, ApiError> {
        let bytes = Bytes::from_request(request, state)
            .await
            .map_err(|rejection| ApiError {
                status: rejection.status(),
                error: invalid(rejection.body_text()),
            })?;
        let json: &[u8] = if bytes.is_empty() { b"{}" } else { &bytes };
        serde_json::from_slice(json)
            .map(Self)
            .map_err(|e| invalid(format!("invalid JSON body: {e}")).into())
    }
}

async fn healthz(State(ctl): Ctl) -> ApiResult<Json<Value>> {
    let sessions = ctl.sessions()?;
    Ok(Json(json!({
        "ok": true,
        "nodes": ctl.nodes()?.len(),
        "sessions": sessions.iter().filter(|s| is_live(s.state)).count(),
        "schema_version": ctl.store().schema_version()?,
    })))
}

async fn metrics(State(ctl): Ctl) -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        ctl.telemetry().snapshot_prometheus_text(),
    )
}

async fn list_sessions(State(ctl): Ctl) -> ApiResult<Json<Value>> {
    Ok(Json(json!({ "sessions": ctl.redacted_sessions()? })))
}

async fn create_session(
    State(ctl): Ctl,
    Body(request): Body<CreateSessionRequest>,
) -> ApiResult<(StatusCode, Json<SessionView>)> {
    Ok((
        StatusCode::CREATED,
        Json(ctl.create_session(request).await?),
    ))
}

async fn get_session(State(ctl): Ctl, Path(id): Path<String>) -> ApiResult<Json<SessionView>> {
    Ok(Json(ctl.view(ctl.session(&id)?)?))
}

async fn close_session(State(ctl): Ctl, Path(id): Path<String>) -> ApiResult<Json<SessionRecord>> {
    ctl.enforce_route_policy("session", "close", &id)?;
    Ok(Json(redacted(ctl.close_session(&id).await?)))
}

async fn escalate_session(
    State(ctl): Ctl,
    Path(id): Path<String>,
) -> ApiResult<Json<EscalatedSession>> {
    ctl.enforce_route_policy("session", "escalate", &id)?;
    Ok(Json(ctl.escalate_session(&id).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecRequest {
    session_id: Option<String>,
    command: String,
    args: Option<Map<String, Value>>,
    args_json: Option<String>,
    #[serde(default)]
    timeout_ms: u64,
}

async fn exec(
    State(ctl): Ctl,
    Path(id): Path<String>,
    Body(request): Body<ExecRequest>,
) -> ApiResult<Response> {
    if request.session_id.is_some_and(|other| other != id) {
        return Err(invalid("'session_id' differs from the session in the path").into());
    }
    let session = ctl.live_session(&id)?;
    let args_json = match (request.args, request.args_json) {
        (Some(_), Some(_)) => return Err(invalid("give either 'args' or 'args_json'").into()),
        (Some(args), None) => Value::Object(args).to_string(),
        (None, args_json) => args_json.unwrap_or_else(|| "{}".to_owned()),
    };

    let _active = (session.state != SessionState::Hibernated).then(|| ctl.begin_activity(&session));
    let response = ctl
        .execute(CommandRequest {
            session_id: Some(id),
            command: request.command,
            args_json,
            timeout_ms: request.timeout_ms,
        })
        .await;
    let status = match &response.error {
        Some(error) => status_for(error.code),
        None => StatusCode::OK,
    };
    Ok((status, Json(response)).into_response())
}

async fn list_nodes(State(ctl): Ctl) -> ApiResult<Json<Value>> {
    Ok(Json(json!({ "nodes": ctl.nodes()? })))
}

async fn register_node(
    State(ctl): Ctl,
    Body(request): Body<RegisterNodeRequest>,
) -> ApiResult<Json<NodeRecord>> {
    Ok(Json(ctl.register_node(request)?))
}

async fn heartbeat(
    State(ctl): Ctl,
    Path(id): Path<String>,
    Body(request): Body<NodeHeartbeatRequest>,
) -> ApiResult<Json<NodeRecord>> {
    Ok(Json(ctl.node_heartbeat(&id, request, now_ms())?))
}

#[derive(Deserialize)]
struct RemoveNodeQuery {
    #[serde(default)]
    force: bool,
}

async fn remove_node(
    State(ctl): Ctl,
    Path(id): Path<String>,
    Query(query): Query<RemoveNodeQuery>,
) -> ApiResult<StatusCode> {
    ctl.enforce_route_policy("vps", "remove", &id)?;
    ctl.remove_node(&id, query.force)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn bootstrap_script(
    State(ctl): Ctl,
    Body(request): Body<BootstrapRequest>,
) -> ApiResult<(
    [(header::HeaderName, &'static str); 1],
    Json<BootstrapScript>,
)> {
    let script = ctl.bootstrap_script(request)?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(script)))
}

async fn download_vanta_node_binary() -> ApiResult<impl IntoResponse> {
    let candidate = std::env::var_os("VANTA_NODE_BIN")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.join("vanta-node")))
        })
        .ok_or_else(|| {
            vanta_proto::VantaError::new(
                vanta_proto::ErrorCode::NotFound,
                "vanta-node binary path not found",
            )
        })?;
    let bytes = tokio::fs::read(&candidate).await.map_err(|err| {
        vanta_proto::VantaError::with_detail(
            vanta_proto::ErrorCode::NotFound,
            format!("vanta-node binary unavailable at {}", candidate.display()),
            err.to_string(),
        )
    })?;
    Ok(([(header::CONTENT_TYPE, "application/octet-stream")], bytes))
}

async fn list_profiles(State(ctl): Ctl) -> ApiResult<Json<Value>> {
    let profiles = ctl.store().list_profiles()?;
    Ok(Json(json!({ "profiles": profiles })))
}

async fn lease_profile(
    State(ctl): Ctl,
    Path(name): Path<String>,
    Body(request): Body<LeaseRequest>,
) -> ApiResult<Json<ProfileMeta>> {
    ctl.enforce_route_policy("profile", "lease", &name)?;
    Ok(Json(ctl.lease_profile(&name, &request)?))
}

async fn put_profile(
    State(ctl): Ctl,
    Path(name): Path<String>,
    Body(request): Body<PutProfileRequest>,
) -> ApiResult<Json<ProfileMeta>> {
    ctl.enforce_route_policy("profile", "write", &name)?;
    Ok(Json(ctl.put_profile_fenced(&name, &request)?))
}

async fn delete_profile(State(ctl): Ctl, Path(name): Path<String>) -> ApiResult<StatusCode> {
    ctl.enforce_route_policy("profile", "delete", &name)?;
    ctl.delete_profile(&name)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn list_flows(State(ctl): Ctl) -> ApiResult<Json<Value>> {
    Ok(Json(json!({ "flows": ctl.store().list_flows()? })))
}

async fn save_flow(
    State(ctl): Ctl,
    Body(flow): Body<FlowSpec>,
) -> ApiResult<(StatusCode, Json<FlowSpec>)> {
    ctl.enforce_route_policy("flow", "save", &flow.name)?;
    ctl.save_flow(&flow)?;
    Ok((StatusCode::CREATED, Json(flow)))
}

async fn get_flow(State(ctl): Ctl, Path(name): Path<String>) -> ApiResult<Json<FlowSpec>> {
    Ok(Json(ctl.flow(&name)?))
}

async fn delete_flow(State(ctl): Ctl, Path(name): Path<String>) -> ApiResult<StatusCode> {
    ctl.enforce_route_policy("flow", "delete", &name)?;
    ctl.delete_flow(&name)?;
    Ok(StatusCode::NO_CONTENT)
}
