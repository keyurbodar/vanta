use crate::control_bridge::AgentTurn;
use crate::http::{ApiError, check_api_access};
use crate::runtime::NodeRuntime;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, Request, State};
use axum::http::header;
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::get;
use axum::{Json, Router};
use bytes::Bytes;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use vanta_cdp_io::{CdpMuxBridge, MuxClientHandle};
use vanta_cdp_wire::{CallId, CdpMessage, CdpRequest, ControlLock, ReplyOrdering};
use vanta_proto::{ErrorCode, VantaError};

const CDP_TIMEOUT_MS: u64 = 5_000;

pub struct CdpProxy {
    addr: SocketAddr,
    task: JoinHandle<()>,
}

impl Drop for CdpProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Clone)]
struct Shared {
    runtime: NodeRuntime,
    addr: SocketAddr,
}

impl CdpProxy {
    pub async fn bind(runtime: NodeRuntime, port: u16) -> Result<Self, VantaError> {
        let failed = |error: std::io::Error| {
            VantaError::with_detail(
                ErrorCode::TransportFailed,
                format!("cannot serve CDP on 127.0.0.1:{port}"),
                error.to_string(),
            )
        };
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
            .await
            .map_err(failed)?;
        let addr = listener.local_addr().map_err(failed)?;
        let shared = Shared { runtime, addr };

        let router = Router::new()
            .route("/json/version", get(version))
            .route("/json/version/", get(version))
            .route("/json", get(list))
            .route("/json/", get(list))
            .route("/json/list", get(list))
            .route("/json/list/", get(list))
            .route("/devtools/browser/{session_id}", get(attach))
            .route_layer(middleware::from_fn_with_state(shared.clone(), guard))
            .with_state(shared);
        let service = router.into_make_service_with_connect_info::<SocketAddr>();
        let task = tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, service).await {
                tracing::error!(%error, "the CDP listener failed");
            }
        });
        Ok(Self { addr, task })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }
}

async fn guard(
    State(shared): State<Shared>,
    request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    if request.headers().contains_key(header::ORIGIN) {
        return Err(ApiError(VantaError::new(
            ErrorCode::PolicyDenied,
            "web pages may not use CDP",
        )));
    }
    check_api_access(shared.runtime.config(), &request)?;
    Ok(next.run(request).await)
}

#[derive(Deserialize)]
struct SessionQuery {
    session_id: Option<String>,
}

fn decode(raw: &str) -> Result<Value, VantaError> {
    serde_json::from_str(raw).map_err(|error| {
        VantaError::with_detail(
            ErrorCode::Internal,
            "malformed CDP response",
            error.to_string(),
        )
    })
}

impl Shared {
    fn socket_url(&self, session_id: &str) -> String {
        let mut path = String::new();
        for byte in session_id.bytes() {
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                path.push(byte.into());
            } else {
                path.push_str(&format!("%{byte:02X}"));
            }
        }
        format!("ws://{}/devtools/browser/{path}", self.addr)
    }

    fn session(&self, query: &SessionQuery) -> Result<String, VantaError> {
        let named = query.session_id.as_deref().filter(|id| !id.is_empty());
        if named.is_none() && self.runtime.browsers().session_count() > 1 {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "several sessions are running; name one with ?session_id=",
            ));
        }
        let id = named.unwrap_or(&self.runtime.config().node_name);
        Ok(self.runtime.canonical_session_id(id))
    }
}

fn not_running(session_id: &str) -> VantaError {
    VantaError::new(
        ErrorCode::NotReady,
        format!("browser session '{session_id}' is not running"),
    )
}

async fn version(
    State(shared): State<Shared>,
    Query(query): Query<SessionQuery>,
) -> Result<Json<Value>, ApiError> {
    let id = shared.session(&query)?;
    let view = shared.runtime.browsers().view(&id);
    let view = view.ok_or_else(|| not_running(&id))?;
    let about = view
        .transport
        .call("Browser.getVersion", None, None, CDP_TIMEOUT_MS)
        .await?;
    let about = decode(&about)?;
    Ok(Json(json!({
        "Browser": about["product"],
        "Protocol-Version": about["protocolVersion"],
        "User-Agent": about["userAgent"],
        "V8-Version": about["jsVersion"],
        "WebKit-Version": about["revision"],
        "webSocketDebuggerUrl": shared.socket_url(&id),
    })))
}

async fn list(
    State(shared): State<Shared>,
    Query(query): Query<SessionQuery>,
) -> Result<Json<Value>, ApiError> {
    let browsers = shared.runtime.browsers();
    let ids = match query.session_id {
        Some(_) => vec![shared.session(&query)?],
        None => browsers
            .list_sessions()
            .iter()
            .filter_map(|session| session["id"].as_str().map(str::to_owned))
            .collect(),
    };
    let mut pages = Vec::new();
    for id in ids {
        let Some(view) = browsers.view(&id) else {
            continue;
        };
        let targets = view
            .transport
            .call("Target.getTargets", None, None, CDP_TIMEOUT_MS)
            .await?;
        let targets = decode(&targets)?;
        for target in targets["targetInfos"].as_array().into_iter().flatten() {
            if target["type"] == "page" {
                pages.push(json!({
                    "id": target["targetId"],
                    "type": "page",
                    "title": target["title"],
                    "url": target["url"],
                    "sessionId": id,
                    "webSocketDebuggerUrl": shared.socket_url(&id),
                }));
            }
        }
    }
    Ok(Json(Value::Array(pages)))
}

async fn attach(
    State(shared): State<Shared>,
    Path(session_id): Path<String>,
    upgrade: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let id = shared.runtime.canonical_session_id(&session_id);
    let view = shared.runtime.browsers().view(&id);
    let url = view.ok_or_else(|| not_running(&id))?.cdp_url;
    Ok(upgrade.on_upgrade(async move |socket| {
        if let Err(error) = serve(&shared.runtime, &id, &url, socket).await {
            tracing::warn!(session_id = id, %error, "a CDP client was cut off");
        }
    }))
}

async fn serve(
    runtime: &NodeRuntime,
    session_id: &str,
    url: &str,
    socket: WebSocket,
) -> Result<(), VantaError> {
    let bridge = CdpMuxBridge::connect(url, Arc::new(ControlLock::default())).await?;
    let mut relay = Relay {
        runtime,
        session_id,
        socket,
        client: bridge.attach_client(ReplyOrdering::ArrivalOrder).await?,
        input_in_flight: HashMap::new(),
        input_queued: HashMap::new(),
        browser_close_queued: VecDeque::new(),
        paused_sessions: HashSet::new(),
        session_to_target: HashMap::new(),
        tab_deadlines: HashMap::new(),
    };
    let ended = relay.run().await;
    relay.client.detach().await;
    bridge.close().await?;
    match ended {
        Ok(()) | Err(Ended::Disconnected) => Ok(()),
        Err(Ended::Failed(error)) => Err(error),
    }
}

enum Ended {
    Disconnected,
    Failed(VantaError),
}

impl From<VantaError> for Ended {
    fn from(error: VantaError) -> Self {
        Self::Failed(error)
    }
}

const QUEUED_IMMEDIATE_DEADLINE: Duration = Duration::from_millis(600);

struct QueuedRequest {
    is_input: bool,
    request: GatedRequest,
}

struct Relay<'a> {
    runtime: &'a NodeRuntime,
    session_id: &'a str,
    socket: WebSocket,
    client: MuxClientHandle,

    input_in_flight: HashMap<Option<String>, Vec<(CallId, AgentTurn)>>,

    input_queued: HashMap<Option<String>, VecDeque<QueuedRequest>>,

    browser_close_queued: VecDeque<(GatedRequest, tokio::time::Instant)>,

    paused_sessions: HashSet<Option<String>>,

    session_to_target: HashMap<String, String>,

    tab_deadlines: HashMap<Option<String>, tokio::time::Instant>,
}

impl Relay<'_> {
    fn sync_tab_deadline(&mut self, cdp_session: &Option<String>, reset_on_progress: bool) {
        let waiting = self
            .input_queued
            .get(cdp_session)
            .is_some_and(|queue| queue.iter().any(|item| !item.is_input));
        if waiting {
            if reset_on_progress || !self.tab_deadlines.contains_key(cdp_session) {
                self.tab_deadlines.insert(
                    cdp_session.clone(),
                    tokio::time::Instant::now() + QUEUED_IMMEDIATE_DEADLINE,
                );
            }
        } else {
            self.tab_deadlines.remove(cdp_session);
        }
    }

    fn next_deadline(&self) -> Option<tokio::time::Instant> {
        let tab_min = self.tab_deadlines.values().copied().min();
        let close_min = self.browser_close_queued.iter().map(|(_, at)| *at).min();
        match (tab_min, close_min) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn has_queued_input(&self, cdp_session: &Option<String>) -> bool {
        !self.paused_sessions.contains(cdp_session)
            && self
                .input_queued
                .get(cdp_session)
                .is_some_and(|queue| queue.iter().any(|item| item.is_input))
    }

    fn target_has_queued_input(&self, close_target_id: Option<&str>) -> bool {
        self.input_queued.iter().any(|(sess, queue)| {
            if self.paused_sessions.contains(sess) || !queue.iter().any(|item| item.is_input) {
                return false;
            }
            match close_target_id {
                None => true,
                Some(wanted) => sess
                    .as_deref()
                    .and_then(|s| self.session_to_target.get(s))
                    .is_some_and(|tid| tid == wanted),
            }
        })
    }

    async fn run(&mut self) -> Result<(), Ended> {
        loop {
            let deadline = self.next_deadline();
            tokio::select! {
                outbound = self.client.recv_frame() => {
                    self.take_from_chrome(outbound.ok_or(Ended::Disconnected)?).await?;
                }
                incoming = self.socket.recv() => match incoming {
                    Some(Ok(Message::Text(text))) => {
                        self.take_from_client(Bytes::copy_from_slice(text.as_bytes())).await?;
                    }
                    Some(Ok(Message::Binary(bytes))) => self.take_from_client(bytes).await?,

                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_)) | Err(_)) | None => return Ok(()),
                },
                () = async {
                    if let Some(at) = deadline {
                        tokio::time::sleep_until(at).await;
                    }
                }, if deadline.is_some() => {
                    self.flush_expired_deadlines().await?;
                }
            }
        }
    }

    async fn flush_tab_fifo(&mut self, cdp_session: &Option<String>) -> Result<(), Ended> {
        self.tab_deadlines.remove(cdp_session);
        let Some(mut queue) = self.input_queued.remove(cdp_session) else {
            return Ok(());
        };
        while let Some(item) = queue.pop_front() {
            let ok = if item.is_input {
                self.forward_input(item.request).await?
            } else {
                self.forward_immediate(item.request).await?
            };
            if !ok {
                for rest in queue {
                    self.answer(human_active(&rest.request.key)).await?;
                }
                return Ok(());
            }
        }
        Ok(())
    }

    async fn flush_expired_deadlines(&mut self) -> Result<(), Ended> {
        let now = tokio::time::Instant::now();
        let expired_tabs: Vec<Option<String>> = self
            .tab_deadlines
            .iter()
            .filter(|(_, at)| **at <= now)
            .map(|(sess, _)| sess.clone())
            .collect();
        for sess in expired_tabs {
            self.flush_tab_fifo(&sess).await?;
        }
        let mut remaining_closes = VecDeque::new();
        while let Some((close_req, at)) = self.browser_close_queued.pop_front() {
            if at > now {
                remaining_closes.push_back((close_req, at));
                continue;
            }

            let target_sessions: Vec<Option<String>> = self
                .input_queued
                .keys()
                .filter(|sess| match close_req.close_target_id.as_deref() {
                    None => true,
                    Some(wanted) => sess
                        .as_deref()
                        .and_then(|s| self.session_to_target.get(s))
                        .is_some_and(|tid| tid == wanted),
                })
                .cloned()
                .collect();
            for sess in target_sessions {
                self.flush_tab_fifo(&sess).await?;
            }
            if !self.forward_immediate(close_req).await? {
                for (rest, _) in remaining_closes {
                    self.answer(human_active(&rest.key)).await?;
                }
                for (rest, _) in std::mem::take(&mut self.browser_close_queued) {
                    self.answer(human_active(&rest.key)).await?;
                }
                return Ok(());
            }
        }
        self.browser_close_queued = remaining_closes;
        Ok(())
    }

    async fn take_from_client(&mut self, frame: Bytes) -> Result<(), Ended> {
        match classify(frame)? {
            ClientRequest::Open(frame) => {
                self.client.send_frame(frame).await?;
            }
            ClientRequest::Refused(answer) => self.answer(answer).await?,
            ClientRequest::Immediate(request) => {
                let cdp_session = request.key.0.clone();
                if request.answers_dialog {
                    let _ = self.forward_immediate(request).await?;
                } else if request.is_browser_close {
                    if self.target_has_queued_input(request.close_target_id.as_deref()) {
                        let deadline = tokio::time::Instant::now() + QUEUED_IMMEDIATE_DEADLINE;
                        self.browser_close_queued.push_back((request, deadline));
                    } else {
                        let _ = self.forward_immediate(request).await?;
                    }
                } else if self.has_queued_input(&cdp_session) {
                    self.input_queued
                        .entry(cdp_session.clone())
                        .or_default()
                        .push_back(QueuedRequest {
                            is_input: false,
                            request,
                        });
                    self.sync_tab_deadline(&cdp_session, false);
                } else {
                    let _ = self.forward_immediate(request).await?;
                }
            }
            ClientRequest::Input(request) => {
                let cdp_session = request.key.0.clone();
                let busy = self
                    .input_in_flight
                    .get(&cdp_session)
                    .is_some_and(|list| !list.is_empty());
                if busy {
                    self.input_queued
                        .entry(cdp_session)
                        .or_default()
                        .push_back(QueuedRequest {
                            is_input: true,
                            request,
                        });
                } else {
                    let _ = self.forward_input(request).await?;
                }
            }
        }
        Ok(())
    }

    async fn take_from_chrome(&mut self, frame: Bytes) -> Result<(), Ended> {
        let mut drained_session: Option<Option<String>> = None;
        let mut newly_paused: Option<Option<String>> = None;
        if let Ok(decoded) = CdpMessage::decode(&frame) {
            match decoded {
                CdpMessage::Response(response) if !self.input_in_flight.is_empty() => {
                    let key = response.session_id.as_deref().map(str::to_owned);
                    if let Some(list) = self.input_in_flight.get_mut(&key)
                        && let Some(pos) = list.iter().position(|(id, _)| *id == response.id)
                    {
                        list.swap_remove(pos);
                        if list.is_empty() {
                            self.input_in_flight.remove(&key);
                            drained_session = Some(key);
                        }
                    }
                }
                CdpMessage::Event(event) => {
                    let key = event.session_id.as_deref().map(str::to_owned);
                    match event.method.as_ref() {
                        "Target.attachedToTarget" => {
                            if let Some(params) = event
                                .params
                                .and_then(|p| serde_json::from_str::<Value>(p.get()).ok())
                                && let Some(sid) = params.get("sessionId").and_then(Value::as_str)
                                && let Some(tid) = params
                                    .get("targetInfo")
                                    .and_then(|t| t.get("targetId"))
                                    .and_then(Value::as_str)
                            {
                                self.session_to_target
                                    .insert(sid.to_owned(), tid.to_owned());
                            }
                        }
                        "Target.detachedFromTarget" => {
                            if let Some(params) = event
                                .params
                                .and_then(|p| serde_json::from_str::<Value>(p.get()).ok())
                                && let Some(sid) = params.get("sessionId").and_then(Value::as_str)
                            {
                                self.session_to_target.remove(sid);
                            }
                        }
                        "Page.javascriptDialogOpening" | "Debugger.paused" => {
                            if self.paused_sessions.insert(key.clone()) {
                                newly_paused = Some(key);
                            }
                        }
                        "Page.javascriptDialogClosed" | "Debugger.resumed" => {
                            self.paused_sessions.remove(&key);
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        let text = String::from_utf8(frame.into()).map_err(|_| Ended::Disconnected)?;
        self.answer(text).await?;

        if let Some(paused_session) = newly_paused {
            if let Some(mut queue) = self.input_queued.remove(&paused_session) {
                let mut remaining = VecDeque::new();
                while let Some(item) = queue.pop_front() {
                    if item.is_input {
                        remaining.push_back(item);
                    } else {
                        let _ = self.forward_immediate(item.request).await?;
                    }
                }
                if !remaining.is_empty() {
                    self.input_queued.insert(paused_session.clone(), remaining);
                }
            }
            self.sync_tab_deadline(&paused_session, false);
            self.drain_ready_browser_closes().await?;
        }

        if let Some(cdp_session) = drained_session {
            while !self.input_in_flight.contains_key(&cdp_session) {
                let next = self
                    .input_queued
                    .get_mut(&cdp_session)
                    .and_then(VecDeque::pop_front);
                let Some(queued) = next else {
                    self.input_queued.remove(&cdp_session);
                    break;
                };
                let ok = if queued.is_input {
                    self.forward_input(queued.request).await?
                } else {
                    self.forward_immediate(queued.request).await?
                };
                if !ok {
                    if let Some(rest) = self.input_queued.remove(&cdp_session) {
                        for item in rest {
                            self.answer(human_active(&item.request.key)).await?;
                        }
                    }
                    break;
                }
            }
            self.sync_tab_deadline(&cdp_session, true);
            self.drain_ready_browser_closes().await?;
        }
        Ok(())
    }

    async fn drain_ready_browser_closes(&mut self) -> Result<(), Ended> {
        let mut remaining = VecDeque::new();
        while let Some((close_req, at)) = self.browser_close_queued.pop_front() {
            if self.target_has_queued_input(close_req.close_target_id.as_deref()) {
                remaining.push_back((close_req, at));
            } else if !self.forward_immediate(close_req).await? {
                for (rest, _) in remaining {
                    self.answer(human_active(&rest.key)).await?;
                }
                for (rest, _) in std::mem::take(&mut self.browser_close_queued) {
                    self.answer(human_active(&rest.key)).await?;
                }
                return Ok(());
            }
        }
        self.browser_close_queued = remaining;
        Ok(())
    }

    async fn forward_immediate(&mut self, request: GatedRequest) -> Result<bool, Ended> {
        let turn = self.runtime.control(self.session_id).try_agent_turn();
        let Ok(_turn) = turn else {
            self.answer(human_active(&request.key)).await?;
            return Ok(false);
        };
        self.client.send_frame(request.frame).await?;
        Ok(true)
    }

    async fn forward_input(&mut self, request: GatedRequest) -> Result<bool, Ended> {
        let turn = self.runtime.control(self.session_id).try_agent_turn();
        let Ok(turn) = turn else {
            self.answer(human_active(&request.key)).await?;
            return Ok(false);
        };
        let (cdp_session, call_id) = request.key;
        self.input_in_flight
            .entry(cdp_session)
            .or_default()
            .push((call_id, turn));
        self.client.send_frame(request.frame).await?;
        Ok(true)
    }

    async fn answer(&mut self, text: String) -> Result<(), Ended> {
        let sent = self.socket.send(Message::Text(text.into())).await;
        sent.map_err(|_| Ended::Disconnected)
    }
}

type RequestKey = (Option<String>, CallId);

struct GatedRequest {
    key: RequestKey,
    answers_dialog: bool,
    is_browser_close: bool,
    close_target_id: Option<String>,
    frame: Bytes,
}

enum ClientRequest {
    Open(Bytes),

    Refused(String),

    Immediate(GatedRequest),

    Input(GatedRequest),
}

const ANSWER_DIALOG: &str = "Page.handleJavaScriptDialog";

fn is_gated(method: &str) -> bool {
    method.starts_with("Input.")
        || matches!(
            method,
            "Page.navigate"
                | "Page.reload"
                | "Page.navigateToHistoryEntry"
                | "Page.setDocumentContent"
                | ANSWER_DIALOG
                | "Page.close"
                | "DOM.setFileInputFiles"
                | "Target.closeTarget"
                | "Browser.close"
        )
}

fn classify(frame: Bytes) -> Result<ClientRequest, VantaError> {
    let CdpMessage::Request(request) = CdpMessage::decode(&frame)? else {
        return Ok(ClientRequest::Open(frame));
    };
    let key = || (request.session_id.as_deref().map(str::to_owned), request.id);
    if request.method == "Target.createBrowserContext" && names_proxy(&request) {
        return Ok(ClientRequest::Refused(refusal(
            &key(),
            ErrorCode::PolicyDenied,
            "browser contexts cannot choose their own proxy here",
        )));
    }
    if !is_gated(&request.method) {
        return Ok(ClientRequest::Open(frame));
    }
    let is_input = request.method.starts_with("Input.");
    let answers_dialog = request.method == ANSWER_DIALOG;
    let is_browser_close = matches!(
        request.method.as_ref(),
        "Target.closeTarget" | "Browser.close"
    );
    let close_target_id = if request.method == "Target.closeTarget" {
        request
            .params
            .and_then(|p| serde_json::from_str::<Value>(p.get()).ok())
            .and_then(|v| v.get("targetId").and_then(Value::as_str).map(str::to_owned))
    } else {
        None
    };
    let gated = GatedRequest {
        key: key(),
        answers_dialog,
        is_browser_close,
        close_target_id,
        frame,
    };
    if is_input {
        Ok(ClientRequest::Input(gated))
    } else {
        Ok(ClientRequest::Immediate(gated))
    }
}

fn human_active(key: &RequestKey) -> String {
    refusal(
        key,
        ErrorCode::HumanTakeoverActive,
        "A human is controlling this session",
    )
}

fn refusal((session, id): &RequestKey, code: ErrorCode, message: &str) -> String {
    let mut answer = json!({
        "id": id,
        "error": { "code": -32000, "message": message, "data": code },
    });
    if let Some(session) = session {
        answer["sessionId"] = json!(session);
    }
    answer.to_string()
}

fn names_proxy(request: &CdpRequest<'_>) -> bool {
    let params = request
        .params
        .and_then(|params| serde_json::from_str::<Value>(params.get()).ok())
        .unwrap_or_default();
    ["proxyServer", "proxyBypassList"]
        .iter()
        .any(|name| params.get(name).is_some_and(|value| !value.is_null()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_context_with_its_own_proxy_is_refused_however_it_is_spelled() {
        let ask = |params: &str| {
            let frame = format!(
                r#"{{"id":7,"method":"Target.create\u0042rowserContext","params":{params}}}"#
            );
            match classify(frame.into()).unwrap() {
                ClientRequest::Refused(answer) => Some(answer),
                ClientRequest::Open(_) => None,
                ClientRequest::Immediate(_) | ClientRequest::Input(_) => panic!("gated"),
            }
        };
        let refused = ask(r#"{"proxy\u0053erver":"http://1.2.3.4:5"}"#).unwrap();
        assert!(refused.contains(r#""id":7"#) && refused.contains("policy_denied"));
        assert!(ask(r#"{"proxyBypassList":"*"}"#).is_some());
        assert!(ask(r#"{"disposeOnDetach":true}"#).is_none());
        assert!(classify(Bytes::from_static(b"{")).is_err());
    }
}
