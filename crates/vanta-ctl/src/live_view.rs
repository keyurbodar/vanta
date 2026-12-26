use crate::ControlPlane;
use crate::auth::{bearer_token, check_embedder, frame_ancestors};
use crate::control::now_secs;
use crate::error::{ApiError, invalid};
use crate::nodes::{HTTPS_SCHEME, http_endpoint, validate_endpoint};
use crate::sessions::{LIVE_VIEW_SCOPE, LOCAL_NODE_ID};
use crate::viewers::ViewerSlot;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, Uri, header};
use axum::response::{Html, IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use rustls::pki_types::ServerName;
use serde::Deserialize;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpStream, ToSocketAddrs, lookup_host};
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{WebSocketStream, client_async};
use vanta_mesh::{LiveViewIo, MeshLiveViewOpen};
use vanta_proto::{ErrorCode, SessionState, VantaError};
use vanta_store::{NodeRecord, SessionRecord};
use vanta_viewer::{parse_read_only_query, render_viewer_html};

type NodeSocket = WebSocketStream<Box<dyn LiveViewIo>>;

const NODE_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

const MAX_VIEWER_MESSAGE_BYTES: usize = 1024 * 1024;
const RTC: &str = "rtc";

struct Viewer {
    session: SessionRecord,
    read_only: bool,
}

fn authorize(
    ctl: &ControlPlane,
    id: &str,
    uri: &Uri,
    headers: &HeaderMap,
) -> Result<Viewer, ApiError> {
    let Query(query) = Query::<Vec<(String, String)>>::try_from_uri(uri)
        .map_err(|_| invalid("unreadable query string"))?;

    let in_query = ["t", "token"].iter().find_map(|name| {
        let (_, value) = query.iter().find(|(key, _)| key == name)?;
        (!value.is_empty()).then_some(value.as_str())
    });
    let token = in_query
        .or_else(|| bearer_token(headers))
        .ok_or_else(|| VantaError::new(ErrorCode::AuthFailed, "missing session token"))?;
    let token = ctl.verifier.verify(token, now_secs())?;
    if token.sid() != id || token.scope() != LIVE_VIEW_SCOPE {
        return Err(ApiError::forbidden(
            "this token does not open this session's live view",
        ));
    }
    check_embedder(&ctl.config.allow_origins, headers)?;

    let session = ctl.live_session(id)?;
    let read_only = token.is_read_only()
        || parse_read_only_query(uri.query().unwrap_or_default())
        || session.read_only;
    Ok(Viewer { session, read_only })
}

pub(crate) async fn live_view(
    State(ctl): State<Arc<ControlPlane>>,
    Path(id): Path<String>,
    uri: Uri,
    headers: HeaderMap,
) -> Result<impl IntoResponse, ApiError> {
    let Viewer { session, read_only } = authorize(&ctl, &id, &uri, &headers)?;
    let html = render_viewer_html(session.render_mode, session.engine, read_only);
    let flag = if read_only { "true" } else { "false" };
    Ok((
        [
            ("x-vanta-read-only", flag),
            (header::CACHE_CONTROL.as_str(), "no-store"),
            (header::REFERRER_POLICY.as_str(), "no-referrer"),
            (header::X_CONTENT_TYPE_OPTIONS.as_str(), "nosniff"),
        ],
        [(
            header::CONTENT_SECURITY_POLICY,
            frame_ancestors(&ctl.config.allow_origins),
        )],
        Html(html),
    ))
}

type MaybeUpgrade = Result<WebSocketUpgrade, WebSocketUpgradeRejection>;

pub(crate) async fn live_view_rtc(
    State(ctl): State<Arc<ControlPlane>>,
    Path(id): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    upgrade: MaybeUpgrade,
) -> Result<Response, ApiError> {
    relay_to_node(&ctl, authorize(&ctl, &id, &uri, &headers)?, upgrade, RTC).await
}

pub(crate) async fn live_view_stream(
    State(ctl): State<Arc<ControlPlane>>,
    Path(id): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    upgrade: MaybeUpgrade,
) -> Result<Response, ApiError> {
    let viewer = authorize(&ctl, &id, &uri, &headers)?;
    relay_to_node(&ctl, viewer, upgrade, "stream").await
}

async fn relay_to_node(
    ctl: &Arc<ControlPlane>,
    viewer: Viewer,
    upgrade: MaybeUpgrade,
    channel: &str,
) -> Result<Response, ApiError> {
    let upgrade = upgrade.map_err(|rejection| ApiError {
        status: rejection.status(),
        error: invalid(rejection.body_text()),
    })?;
    let slot = ctl.join_viewers(&viewer.session.id, !viewer.read_only);

    if !viewer.read_only && ctl.live_session(&viewer.session.id)?.read_only {
        return Err(VantaError::new(
            ErrorCode::ReadOnlyViolation,
            "the session was just locked read-only: connect again to watch",
        )
        .into());
    }

    let node = connect_to_node(ctl, &viewer, channel).await?;

    let unseen_input = (channel == RTC && !viewer.read_only).then_some(viewer.session);
    Ok(upgrade
        .max_message_size(MAX_VIEWER_MESSAGE_BYTES)
        .on_upgrade(async move |socket| relay(socket, node, slot, unseen_input).await))
}

fn connect_failed(session: &SessionRecord, detail: impl ToString) -> VantaError {
    VantaError::with_detail(
        ErrorCode::TransportFailed,
        format!("cannot open the live view on node '{}'", session.node_id),
        detail.to_string(),
    )
}

async fn connect_to_node(
    ctl: &ControlPlane,
    viewer: &Viewer,
    channel: &str,
) -> Result<NodeSocket, VantaError> {
    let session = &viewer.session;
    if matches!(
        session.state,
        SessionState::Hibernating | SessionState::Hibernated
    ) {
        return Err(VantaError::new(
            ErrorCode::NotReady,
            format!("session '{}' is hibernated: resume it first", session.id),
        ));
    }
    let node = match session.node_id.as_str() {
        LOCAL_NODE_ID => None,
        id => Some(ctl.node(id)?),
    };
    let endpoint = match &node {
        None => ctl.config.local_http_endpoint.as_deref(),
        Some(node) => http_endpoint(node),
    }
    .ok_or_else(|| {
        VantaError::new(
            ErrorCode::NotReady,
            format!(
                "node '{}' has no HTTP address for live views",
                session.node_id
            ),
        )
    })?;
    let connecting = async {
        let (stream, base) = open_stream(ctl, session, node.as_ref(), endpoint).await?;
        let query = if viewer.read_only { "?ro=1" } else { "" };
        let mut request = format!("{base}/s/{}/{channel}{query}", session.id)
            .into_client_request()
            .map_err(|e| connect_failed(session, e))?;

        let token = ctl.sign_for_node(session, viewer.read_only)?;
        let mut bearer = HeaderValue::try_from(format!("Bearer {token}"))
            .map_err(|e| connect_failed(session, e))?;
        bearer.set_sensitive(true);
        request.headers_mut().insert(header::AUTHORIZATION, bearer);
        let (socket, _) = client_async(request, stream)
            .await
            .map_err(|e| connect_failed(session, e))?;
        Ok(socket)
    };
    timeout(NODE_CONNECT_TIMEOUT, connecting)
        .await
        .unwrap_or_else(|_| Err(connect_failed(session, "timed out")))
}

async fn open_stream(
    ctl: &ControlPlane,
    session: &SessionRecord,
    node: Option<&NodeRecord>,
    endpoint: &str,
) -> Result<(Box<dyn LiveViewIo>, String), VantaError> {
    let failed = |detail: String| connect_failed(session, detail);
    if let Some(authority) = endpoint.strip_prefix(HTTPS_SCHEME) {
        let host = validate_endpoint(authority)?.to_owned();
        let name = ServerName::try_from(host).map_err(|e| failed(e.to_string()))?;
        let tcp = dial(authority).await.map_err(|e| failed(e.to_string()))?;
        let tls = TlsConnector::from(ctl.node_tls.clone());
        let stream = tls
            .connect(name, tcp)
            .await
            .map_err(|e| failed(e.to_string()))?;
        return Ok((Box::new(stream), format!("wss://{authority}")));
    }

    let addrs: Vec<SocketAddr> = lookup_host(endpoint)
        .await
        .map(Iterator::collect)
        .unwrap_or_default();
    if let Some(addr) = addrs.first()
        && addrs.iter().all(|a| a.ip().to_canonical().is_loopback())
    {
        let tcp = dial(addr).await.map_err(|e| failed(e.to_string()))?;
        return Ok((Box::new(tcp), format!("ws://{endpoint}")));
    }

    let refusal = match node {
        Some(node) => match open_tunnel(ctl, session, node, endpoint).await {
            Ok(opened) => return Ok(opened),
            Err(error) => failed(format!(
                "the encrypted mesh tunnel failed ({error}), and clear text is not allowed"
            )),
        },
        None => VantaError::new(
            ErrorCode::PolicyDenied,
            "refusing to send a live view in clear text beyond this machine",
        ),
    };
    if !ctl.config.allow_insecure_ws {
        return Err(refusal);
    }
    tracing::warn!(
        session = session.id,
        node = session.node_id,
        "relaying a live view in clear text"
    );
    let tcp = dial(endpoint).await.map_err(|e| failed(e.to_string()))?;
    Ok((Box::new(tcp), format!("ws://{endpoint}")))
}

async fn open_tunnel(
    ctl: &ControlPlane,
    session: &SessionRecord,
    node: &NodeRecord,
    endpoint: &str,
) -> Result<(Box<dyn LiveViewIo>, String), VantaError> {
    let port = endpoint.rsplit_once(':').and_then(|(_, p)| p.parse().ok());
    let port: u16 = port.ok_or_else(|| invalid("endpoint must be host:port"))?;
    let open = MeshLiveViewOpen {
        session_id: session.id.clone(),
        http_port: port,
        http_ip: endpoint.parse::<SocketAddr>().ok().map(|addr| addr.ip()),
    };
    let tunnel = ctl.mesh.open_live_view(node, open).await?;

    Ok((Box::new(tunnel), format!("ws://localhost:{port}")))
}

async fn dial(addr: impl ToSocketAddrs) -> io::Result<TcpStream> {
    let stream = TcpStream::connect(addr).await?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewerIntent {
    Present,
    TakeControl,
    ReleaseControl,
}

fn viewer_intent(message: &Message) -> Option<ViewerIntent> {
    #[derive(Deserialize)]
    struct Envelope {
        #[serde(rename = "type")]
        kind: String,
        #[serde(alias = "eventType")]
        event: Option<String>,
    }
    let json = match message {
        Message::Text(text) => text.as_bytes(),

        Message::Binary(bytes) => bytes,
        _ => return None,
    };
    let Envelope { kind, event } = serde_json::from_slice(json).ok()?;
    match (kind.as_str(), event.as_deref()) {
        ("offer" | "ice", _) | ("mouse", Some("move")) | ("input_mouse", Some("mouseMoved")) => {
            Some(ViewerIntent::Present)
        }
        ("mouse" | "key" | "input_mouse" | "input_keyboard", Some(_)) => {
            Some(ViewerIntent::TakeControl)
        }
        ("release_control", _) => Some(ViewerIntent::ReleaseControl),
        _ => None,
    }
}

async fn relay(
    viewer: WebSocket,
    node: NodeSocket,
    slot: ViewerSlot,
    unseen_input: Option<SessionRecord>,
) {
    let ctl = slot.ctl.clone();
    let in_use = unseen_input.map(|session| ctl.begin_activity(&session));
    let (mut to_viewer, mut from_viewer) = viewer.split();
    let (mut to_node, mut from_node) = node.split();
    let upstream = async {
        while let Some(Ok(message)) = from_viewer.next().await {
            let intent = viewer_intent(&message).filter(|_| slot.writable);
            let Some(message) = for_node(message) else {
                continue;
            };
            if intent.is_some() {
                ctl.touch(&slot.session_id);
            }
            if intent == Some(ViewerIntent::TakeControl)
                && let Err(error) = ctl.note_viewer_takeover(&slot.session_id)
            {
                tracing::warn!(session = slot.session_id, %error, "takeover not recorded");
            }
            let last = message.is_close();
            if to_node.send(message).await.is_err() || last {
                break;
            }

            if intent == Some(ViewerIntent::ReleaseControl)
                && let Err(error) = ctl.release_control(&slot.session_id).await
            {
                tracing::warn!(session = slot.session_id, %error, "control not given back");
            }
        }
    };
    let downstream = async {
        while let Some(Ok(message)) = from_node.next().await {
            let Some(message) = for_viewer(message) else {
                continue;
            };
            let last = matches!(message, Message::Close(_));
            if to_viewer.send(message).await.is_err() || last {
                break;
            }
        }
    };
    tokio::select! {
        () = upstream => {}
        () = downstream => {}
        () = slot.cut() => {}
    }

    drop(slot);
    drop(in_use);

    let close_viewer = async {
        let _ = to_viewer.close().await;
        while let Some(Ok(_)) = from_viewer.next().await {}
    };
    let close_node = async {
        let _ = to_node.close().await;
        while let Some(Ok(_)) = from_node.next().await {}
    };
    let _ = timeout(CLOSE_TIMEOUT, async {
        tokio::join!(close_viewer, close_node)
    })
    .await;
}

fn for_node(message: Message) -> Option<tungstenite::Message> {
    Some(match message {
        Message::Text(text) => tungstenite::Message::text(text.as_str()),
        Message::Binary(bytes) => tungstenite::Message::Binary(bytes),
        Message::Close(frame) => {
            tungstenite::Message::Close(frame.map(|f| tungstenite::protocol::CloseFrame {
                code: f.code.into(),
                reason: f.reason.as_str().into(),
            }))
        }
        Message::Ping(_) | Message::Pong(_) => return None,
    })
}

fn for_viewer(message: tungstenite::Message) -> Option<Message> {
    Some(match message {
        tungstenite::Message::Text(text) => Message::text(text.as_str()),
        tungstenite::Message::Binary(bytes) => Message::Binary(bytes),
        tungstenite::Message::Close(frame) => Message::Close(frame.map(|f| CloseFrame {
            code: f.code.into(),
            reason: f.reason.as_str().into(),
        })),
        tungstenite::Message::Ping(_)
        | tungstenite::Message::Pong(_)
        | tungstenite::Message::Frame(_) => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_deliberate_input_takes_control() {
        use ViewerIntent::{Present, ReleaseControl, TakeControl};
        for (json, expected) in [
            (
                r#"{"type":"input_mouse","eventType":"mousePressed","x":1,"y":2}"#,
                Some(TakeControl),
            ),
            (
                r#"{"type":"input_mouse","eventType":"mouseWheel","x":1,"y":2}"#,
                Some(TakeControl),
            ),
            (
                r#"{"type":"input_mouse","eventType":"mouseMoved","x":1,"y":2}"#,
                Some(Present),
            ),
            (
                r#"{"type":"input_keyboard","eventType":"keyDown","key":"a"}"#,
                Some(TakeControl),
            ),
            (
                r#"{"type":"mouse","event":"down","x":1,"y":2}"#,
                Some(TakeControl),
            ),
            (
                r#"{"type":"mouse","event":"move","x":1,"y":2}"#,
                Some(Present),
            ),
            (
                r#"{"type":"key","event":"down","key":"a"}"#,
                Some(TakeControl),
            ),
            (r#"{"type":"offer","sdp":"v=0"}"#, Some(Present)),
            (r#"{"type":"ice","candidate":""}"#, Some(Present)),
            (r#"{"type":"release_control"}"#, Some(ReleaseControl)),
            (r#"{"type":"ack","seq":7}"#, None),
            ("hello", None),
        ] {
            assert_eq!(viewer_intent(&Message::text(json)), expected, "{json}");
            let binary = Message::Binary(json.as_bytes().to_vec().into());
            assert_eq!(viewer_intent(&binary), expected, "{json}");
        }
    }
}
