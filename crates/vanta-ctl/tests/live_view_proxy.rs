use axum::Router;
use axum::extract::ws::{CloseFrame, Message as AxumMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{OriginalUri, State};
use axum::http::HeaderMap;
use futures_util::{SinkExt, StreamExt};
use rustls::pki_types::ServerName;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{WebSocketStream, client_async};
use vanta_ctl::{
    ControlPlane, ControlPlaneConfig, SessionView, TlsListener, load_tls_config, router,
};
use vanta_mcp::{McpCommandExecutor, async_trait};
use vanta_mesh::{
    ClientAuth, MeshCa, MeshHandler, MeshPeer, MeshRequest, MeshResponse, MeshServer,
    MeshServerConfig, NodeIdentity, PeerTrust,
};
use vanta_node::{Cli, Commands, NodeRuntime, NodeServer, ctl_link};
use vanta_proto::{
    CommandRequest, CommandResponse, ControlMode, ErrorCode, SessionState, VantaError,
};
use vanta_store::HbStore;
use vanta_vault::{SessionTokenClaims, TokenSigner, TokenVerifier, VaultKey};

const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
const TICK: Duration = Duration::from_secs(10);

struct NoBrowser;

#[async_trait]
impl McpCommandExecutor for NoBrowser {
    async fn execute(&self, _request: CommandRequest) -> CommandResponse {
        CommandResponse::ok("null", 0)
    }
}

#[derive(Clone, Default)]
struct Backend(Arc<Mutex<Vec<(String, bool)>>>);

impl Backend {
    async fn start() -> (Self, String) {
        let backend = Self::default();
        let app = Router::new()
            .fallback(Self::upgrade)
            .with_state(backend.clone());
        (backend, serve(app).await.to_string())
    }

    async fn upgrade(
        State(backend): State<Self>,
        OriginalUri(uri): OriginalUri,
        headers: HeaderMap,
        ws: WebSocketUpgrade,
    ) -> axum::response::Response {
        let bearer = headers["authorization"].to_str().unwrap();
        let token = bearer.strip_prefix("Bearer ").unwrap();
        let verifier = TokenVerifier::hs256(SECRET).unwrap();
        let token = verifier.verify(token, now_secs()).unwrap();
        let seen = (uri.to_string(), token.is_read_only());
        backend.0.lock().unwrap().push(seen);
        ws.on_upgrade(Self::echo)
    }

    async fn echo(mut socket: WebSocket) {
        while let Some(Ok(message)) = socket.recv().await {
            let reply = match message {
                AxumMessage::Text(text) if text.as_str() == "bye" => {
                    AxumMessage::Close(Some(CloseFrame {
                        code: 4001,
                        reason: "node says bye".into(),
                    }))
                }
                AxumMessage::Text(text) => AxumMessage::text(format!("node:{text}")),
                AxumMessage::Binary(bytes) => AxumMessage::Binary(bytes),
                _ => continue,
            };
            socket.send(reply).await.unwrap();
        }
    }

    fn seen(&self) -> Vec<(String, bool)> {
        self.0.lock().unwrap().clone()
    }
}

async fn serve(app: Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    addr
}

fn control_plane(http_endpoint: Option<String>) -> Arc<ControlPlane> {
    control_plane_with(http_endpoint, |_| {})
}

fn control_plane_with(
    http_endpoint: Option<String>,
    adjust: impl FnOnce(&mut ControlPlaneConfig),
) -> Arc<ControlPlane> {
    let mut config = ControlPlaneConfig::new(SECRET, VaultKey::from_bytes([7; 32]));
    config.mesh_connect_timeout = Duration::from_millis(200);
    config.local_executor = Some(Arc::new(NoBrowser));
    config.local_http_endpoint = http_endpoint;
    adjust(&mut config);
    ControlPlane::new(HbStore::open_in_memory().unwrap(), config).unwrap()
}

async fn create(ctl: &ControlPlane, body: Value) -> SessionView {
    let request = serde_json::from_value(body).unwrap();
    ctl.create_session(request).await.unwrap()
}

fn socket_path(link: &Option<String>, channel: &str) -> String {
    let link = link.as_deref().unwrap();
    let (path, query) = link.split_once('?').unwrap();
    format!("{path}/{channel}?{query}")
}

async fn dial(
    addr: SocketAddr,
    path: &str,
    headers: &[(&'static str, &str)],
) -> Result<WebSocketStream<TcpStream>, u16> {
    let mut request = format!("ws://{addr}{path}").into_client_request().unwrap();
    for (name, value) in headers {
        request.headers_mut().insert(*name, value.parse().unwrap());
    }
    let stream = TcpStream::connect(addr).await.unwrap();
    match timeout(TICK, client_async(request, stream)).await.unwrap() {
        Ok((socket, _)) => Ok(socket),
        Err(WsError::Http(response)) => {
            let body = response.body().as_deref().unwrap_or_default();
            eprintln!("{}: {}", response.status(), String::from_utf8_lossy(body));
            Err(response.status().as_u16())
        }
        Err(error) => panic!("{path}: {error}"),
    }
}

async fn next<S: AsyncRead + AsyncWrite + Unpin>(socket: &mut WebSocketStream<S>) -> Message {
    let message = timeout(TICK, socket.next()).await.unwrap();
    message.expect("socket ended").unwrap()
}

fn now_secs() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    now.as_secs()
}

fn claims(sid: &str) -> SessionTokenClaims {
    SessionTokenClaims {
        sid: sid.to_owned(),
        read_only: false,
        scope: "live-view".to_owned(),
        node_id: "local".to_owned(),
        exp: now_secs() + 600,
        iat: now_secs() - 600,
        iss: "vanta-ctl".to_owned(),
    }
}

fn sign(claims: &SessionTokenClaims) -> String {
    TokenSigner::hs256(SECRET).unwrap().sign(claims).unwrap()
}

#[tokio::test]
async fn frames_cross_in_both_directions() {
    let (backend, node) = Backend::start().await;
    let ctl = control_plane(Some(node));
    let addr = serve(router(ctl.clone())).await;
    let view = create(&ctl, json!({})).await;
    let id = &view.session.id;

    for channel in ["rtc", "stream"] {
        let path = socket_path(&view.live_view_url, channel);
        let mut socket = dial(addr, &path, &[]).await.unwrap();
        socket.send(Message::text("héllo")).await.unwrap();
        assert_eq!(next(&mut socket).await, Message::text("node:héllo"));
        let big = Message::binary(vec![7u8; 300_000]);
        socket.send(big.clone()).await.unwrap();
        assert_eq!(next(&mut socket).await, big);

        socket.send(Message::text("bye")).await.unwrap();
        let Message::Close(Some(close)) = next(&mut socket).await else {
            panic!("expected a close frame");
        };
        assert_eq!(u16::from(close.code), 4001);
        assert_eq!(close.reason.as_str(), "node says bye");
    }
    assert_eq!(
        backend.seen(),
        [
            (format!("/s/{id}/rtc"), false),
            (format!("/s/{id}/stream"), false)
        ]
    );
}

#[tokio::test]
async fn read_only_reaches_the_node_whoever_asks_for_it() {
    let (backend, node) = Backend::start().await;
    let ctl = control_plane(Some(node));
    let addr = serve(router(ctl.clone())).await;
    let view = create(&ctl, json!({})).await;
    let locked = create(&ctl, json!({ "read_only": true })).await;
    let old_writable = sign(&claims(&locked.session.id));

    let paths = [
        socket_path(&view.read_only_url, "rtc").replace("ro=1&", ""),
        format!("{}&readOnly=true", socket_path(&view.live_view_url, "rtc")),
        socket_path(&locked.live_view_url, "stream"),
        format!("/s/{}/stream?t={old_writable}", locked.session.id),
    ];
    for path in &paths {
        dial(addr, path, &[]).await.unwrap();
        let (uri, token_read_only) = backend.seen().pop().unwrap();
        assert!(uri.ends_with("?ro=1"), "{path} became {uri}");
        assert!(token_read_only, "{path}");
    }
    assert_eq!(backend.seen().len(), paths.len());
}

#[tokio::test]
async fn sockets_reject_bad_tokens_and_foreign_pages() {
    let (backend, node) = Backend::start().await;
    let ctl = control_plane(Some(node));
    let addr = serve(router(ctl.clone())).await;
    let view = create(&ctl, json!({})).await;
    let other = create(&ctl, json!({})).await;
    let id = &view.session.id;
    let good = sign(&claims(id));
    let forged = TokenSigner::hs256(&[9; 32]).unwrap();
    let forged = forged.sign(&claims(id)).unwrap();
    let expired = sign(&SessionTokenClaims {
        exp: now_secs() - 1,
        ..claims(id)
    });
    let wrong_scope = sign(&SessionTokenClaims {
        scope: "cdp".into(),
        ..claims(id)
    });
    let other_session = sign(&claims(&other.session.id));
    let bearer = format!("Bearer {good}");

    for channel in ["rtc", "stream"] {
        let path = format!("/s/{id}/{channel}");
        for (query, expected) in [
            (String::new(), 401),
            ("?t=".to_owned(), 401),
            ("?t=garbage".to_owned(), 401),
            (format!("?t={forged}"), 401),
            (format!("?token={expired}"), 401),
            (format!("?t={wrong_scope}"), 403),
            (format!("?t={other_session}"), 403),
        ] {
            let refused = dial(addr, &format!("{path}{query}"), &[]).await;
            assert_eq!(refused.unwrap_err(), expected, "{channel}{query}");
        }
        let url = format!("{path}?t={good}");
        let evil = dial(addr, &url, &[("origin", "http://evil.com")]).await;
        assert_eq!(evil.unwrap_err(), 403);
        assert!(backend.seen().is_empty(), "a refused viewer got through");

        dial(addr, &format!("{path}?token={good}"), &[])
            .await
            .unwrap();
        dial(addr, &path, &[("authorization", &bearer)])
            .await
            .unwrap();

        let own = format!("http://{addr}");
        dial(addr, &url, &[("origin", &own)]).await.unwrap();
        backend.0.lock().unwrap().clear();
    }
    ctl.close_session(id).await.unwrap();
    let closed = dial(addr, &format!("/s/{id}/rtc?t={good}"), &[]).await;
    assert_eq!(closed.unwrap_err(), 404);
}

#[tokio::test]
async fn nodes_without_a_working_http_address_are_a_clean_error() {
    let ctl = control_plane(None);
    let addr = serve(router(ctl.clone())).await;
    let view = create(&ctl, json!({})).await;
    let path = socket_path(&view.live_view_url, "rtc");
    assert_eq!(dial(addr, &path, &[]).await.unwrap_err(), 503);

    let vacant = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let vacant_addr = vacant.local_addr().unwrap().to_string();
    drop(vacant);
    let ctl = control_plane(Some(vacant_addr));
    let addr = serve(router(ctl.clone())).await;
    let view = create(&ctl, json!({})).await;
    let path = socket_path(&view.live_view_url, "stream");
    assert_eq!(dial(addr, &path, &[]).await.unwrap_err(), 502);
}

#[tokio::test]
async fn sockets_reach_the_http_address_a_node_registered() {
    let (backend, http) = Backend::start().await;
    let ctl = control_plane(None);
    let register = |http: &str| {
        let node = json!({
            "id": "vps-1", "endpoint": "127.0.0.1:1", "ram_total_mb": 16_000,
            "http_endpoint": http,
        });
        ctl.register_node(serde_json::from_value(node).unwrap())
    };
    for bad in ["nowhere", "http://a:1", "https://a", "a:1/x", "a@b:1"] {
        assert!(register(bad).is_err(), "{bad}");
    }
    register(&http).unwrap();
    let addr = serve(router(ctl.clone())).await;
    let view = create(&ctl, json!({ "vps_target": "vps-1" })).await;
    let path = socket_path(&view.live_view_url, "stream");
    let mut socket = dial(addr, &path, &[]).await.unwrap();
    socket.send(Message::text("hi")).await.unwrap();
    assert_eq!(next(&mut socket).await, Message::text("node:hi"));
    assert_eq!(backend.seen().len(), 1);
}

fn write_identity(dir: &Path, identity: &NodeIdentity) -> [std::path::PathBuf; 2] {
    let paths = [dir.join("tls.crt"), dir.join("tls.key")];
    std::fs::write(&paths[0], identity.cert_pem()).unwrap();
    std::fs::write(&paths[1], identity.key_pem()).unwrap();
    paths
}

async fn dial_tls(addr: SocketAddr, ca: &MeshCa) -> TlsStream<TcpStream> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(ca.cert_der()).unwrap();
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let stream = TcpStream::connect(addr).await.unwrap();
    let name = ServerName::try_from("localhost").unwrap();
    let connecting = TlsConnector::from(Arc::new(config)).connect(name, stream);
    timeout(TICK, connecting).await.unwrap().unwrap()
}

#[tokio::test]
async fn sockets_work_over_native_tls_past_a_stalled_handshake() {
    let (_backend, node) = Backend::start().await;
    let ctl = control_plane(Some(node));
    let ca = MeshCa::generate("test").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let [cert, key] = write_identity(dir.path(), &ca.issue(&["localhost"]).unwrap());
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let listener = TlsListener::new(tcp, load_tls_config(&cert, &key).unwrap()).unwrap();
    let app = router(ctl.clone());
    tokio::spawn(async move { axum::serve(listener, app).await });

    let _stalled = TcpStream::connect(addr).await.unwrap();
    let stream = dial_tls(addr, &ca).await;
    let version = stream.get_ref().1.protocol_version();
    assert_eq!(version, Some(rustls::ProtocolVersion::TLSv1_3));
    let view = create(&ctl, json!({})).await;
    let path = socket_path(&view.live_view_url, "rtc");
    let (mut socket, _) = client_async(format!("wss://{addr}{path}"), stream)
        .await
        .unwrap();
    socket.send(Message::text("secret")).await.unwrap();
    assert_eq!(next(&mut socket).await, Message::text("node:secret"));

    assert!(load_tls_config(&key, &key).is_err());
    assert!(load_tls_config(&cert, &cert).is_err());
    assert!(load_tls_config(&dir.path().join("none"), &key).is_err());
}

fn vanta_ctl(dir: &Path, args: &[&str]) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_vanta-ctl"));
    command
        .env_clear()
        .current_dir(dir)
        .args(["serve", "--mesh-bind", "127.0.0.1:0"])
        .args(["--jwt-secret", std::str::from_utf8(SECRET).unwrap()])
        .args(["--vault-passphrase", "correct horse battery staple"])
        .args(args)
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

#[tokio::test]
async fn the_binary_serves_https() {
    let ca = MeshCa::generate("test").unwrap();
    let dir = tempfile::tempdir().unwrap();
    write_identity(dir.path(), &ca.issue(&["localhost"]).unwrap());
    let tls = ["--tls-cert", "tls.crt", "--tls-key", "tls.key"];
    let args = [&["--bind", "127.0.0.1:0"][..], &tls].concat();
    let mut child = vanta_ctl(dir.path(), &args)
        .env("NO_COLOR", "1")
        .spawn()
        .unwrap();
    let mut log = BufReader::new(child.stderr.take().unwrap()).lines();
    let addr: SocketAddr = loop {
        let line = timeout(TICK, log.next_line()).await.unwrap().unwrap();
        let line = line.expect("vanta-ctl exited");
        if let Some((_, rest)) = line.split_once("http=") {
            break rest.split(' ').next().unwrap().parse().unwrap();
        }
    };
    let mut stream = dial_tls(addr, &ca).await;
    let request = "GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut reply = String::new();
    timeout(TICK, stream.read_to_string(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
}

#[tokio::test]
async fn the_binary_refuses_unsafe_or_incomplete_flags() {
    let ca = MeshCa::generate("test").unwrap();
    let dir = tempfile::tempdir().unwrap();
    write_identity(dir.path(), &ca.issue(&["localhost"]).unwrap());
    let tls = ["--tls-cert", "tls.crt", "--tls-key", "tls.key"];
    let open = ["--bind", "0.0.0.0:0"];
    for (args, reason) in [
        (open.to_vec(), "--api-token"),
        ([&open[..], &tls].concat(), "--api-token"),
        (tls[..2].to_vec(), "--tls-key"),
        (tls[2..].to_vec(), "--tls-cert"),
    ] {
        let output = timeout(TICK, vanta_ctl(dir.path(), &args).output());
        let output = output.await.unwrap().unwrap();
        assert!(!output.status.success(), "{args:?}");
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(log.contains(reason), "{args:?}: {log}");
    }
}

struct PlainNode;

impl MeshHandler for PlainNode {
    async fn handle_request(
        &self,
        _peer: &MeshPeer,
        _request: MeshRequest,
    ) -> Result<MeshResponse, VantaError> {
        Ok(MeshResponse::ExecCommand(CommandResponse::ok("null", 0)))
    }
}

fn mesh_node(ctl: &ControlPlane, name: &str) -> MeshServer {
    let identity = ctl.issue_node_identity(name).unwrap();
    let ca = NodeIdentity::from_pem(ctl.mesh_ca_pem(), identity.key_pem()).unwrap();
    let auth = ClientAuth::Required(PeerTrust::Ca(vec![ca.cert_der()]));
    let config = MeshServerConfig::new(([127, 0, 0, 1], 0).into(), identity, auth);
    MeshServer::bind(config, PlainNode).unwrap()
}

fn register(ctl: &ControlPlane, id: &str, mesh: &str, http: &str) {
    let node = json!({
        "id": id, "endpoint": mesh, "ram_total_mb": 16_000, "http_endpoint": http,
    });
    ctl.register_node(serde_json::from_value(node).unwrap())
        .unwrap();
}

fn own_address() -> Option<std::net::IpAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    socket.connect("192.0.2.1:9").ok()?;
    Some(socket.local_addr().unwrap().ip()).filter(|ip| !ip.is_loopback())
}

#[tokio::test]
async fn clear_text_never_leaves_the_machine_unless_allowed() {
    let Some(ip) = own_address() else {
        eprintln!("skipped: this machine has only loopback");
        return;
    };
    let backend = Backend::default();
    let app = Router::new()
        .fallback(Backend::upgrade)
        .with_state(backend.clone());
    let listener = TcpListener::bind("0.0.0.0:0").await.unwrap();
    let http = format!("{ip}:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move { axum::serve(listener, app).await });

    for (allow, expected) in [(false, Some((502, 403))), (true, None)] {
        let ctl = control_plane_with(Some(http.clone()), |c| c.allow_insecure_ws = allow);
        register(&ctl, "vps-1", "127.0.0.1:1", &http);
        let addr = serve(router(ctl.clone())).await;
        let remote = create(&ctl, json!({ "vps_target": "vps-1" })).await;
        let local = create(&ctl, json!({ "vps_target": "local" })).await;
        let remote = dial(addr, &socket_path(&remote.live_view_url, "stream"), &[]).await;
        let local = dial(addr, &socket_path(&local.live_view_url, "stream"), &[]).await;
        match expected {
            Some((remote_status, local_status)) => {
                assert_eq!(remote.unwrap_err(), remote_status);
                assert_eq!(local.unwrap_err(), local_status);
                assert!(backend.seen().is_empty(), "a token was sent in clear text");
            }
            None => {
                remote.unwrap();
                local.unwrap();
                assert_eq!(backend.seen().len(), 2);
            }
        }
    }
}

#[tokio::test]
async fn live_views_reach_remote_nodes_through_the_encrypted_mesh() {
    let (backend, http) = Backend::start().await;
    let port = http.rsplit_once(':').unwrap().1;
    let ctl = control_plane_with(None, |c| c.mesh_connect_timeout = Duration::from_secs(5));
    let mesh = mesh_node(&ctl, "vps-1");

    let public = format!("203.0.113.7:{port}");
    register(&ctl, "vps-1", &mesh.local_addr().to_string(), &public);
    let addr = serve(router(ctl.clone())).await;
    let view = create(&ctl, json!({ "vps_target": "vps-1" })).await;
    for (link, read_only) in [(&view.live_view_url, false), (&view.read_only_url, true)] {
        for channel in ["rtc", "stream"] {
            let path = socket_path(link, channel);
            let mut socket = dial(addr, &path, &[]).await.unwrap();
            socket.send(Message::text("key:a")).await.unwrap();
            assert_eq!(next(&mut socket).await, Message::text("node:key:a"));
            let frame = Message::binary(vec![7u8; 300_000]);
            socket.send(frame.clone()).await.unwrap();
            assert_eq!(next(&mut socket).await, frame);
            socket.send(Message::text("bye")).await.unwrap();
            assert!(matches!(next(&mut socket).await, Message::Close(Some(_))));
            assert_eq!(backend.seen().pop().unwrap().1, read_only);
        }
    }
    mesh.shutdown().await.unwrap();
    let path = socket_path(&view.live_view_url, "rtc");
    assert_eq!(dial(addr, &path, &[]).await.unwrap_err(), 502);
}

#[tokio::test]
async fn nodes_may_serve_live_views_over_tls() {
    let ca = MeshCa::generate("site").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let [cert, key] = write_identity(dir.path(), &ca.issue(&["localhost"]).unwrap());
    let backend = Backend::default();
    let app = Router::new()
        .fallback(Backend::upgrade)
        .with_state(backend.clone());
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http = format!("https://localhost:{}", tcp.local_addr().unwrap().port());
    let listener = TlsListener::new(tcp, load_tls_config(&cert, &key).unwrap()).unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });

    for trusted in [false, true] {
        let ctl = control_plane_with(None, |c| {
            c.node_tls_ca = trusted.then(|| ca.cert_pem().to_owned());

            c.allow_insecure_ws = true;
        });
        register(&ctl, "vps-1", "127.0.0.1:1", &http);
        let addr = serve(router(ctl.clone())).await;
        let view = create(&ctl, json!({ "vps_target": "vps-1" })).await;
        let path = socket_path(&view.live_view_url, "stream");
        let outcome = dial(addr, &path, &[]).await;
        if trusted {
            let mut socket = outcome.unwrap();
            socket.send(Message::text("hi")).await.unwrap();
            assert_eq!(next(&mut socket).await, Message::text("node:hi"));
        } else {
            assert_eq!(outcome.unwrap_err(), 502);
            assert!(backend.seen().is_empty());
        }
    }
}

async fn session_action(ctl: &ControlPlane, id: &str, action: &str) -> CommandResponse {
    ctl.execute(CommandRequest {
        session_id: Some(id.to_owned()),
        command: "session".to_owned(),
        args_json: json!({ "action": action }).to_string(),
        timeout_ms: 0,
    })
    .await
}

#[tokio::test]
async fn locking_disconnects_writers_and_leaving_gives_control_back() {
    let (backend, node) = Backend::start().await;
    let (_, mesh_http) = Backend::start().await;
    let ctl = control_plane_with(Some(node), |c| {
        c.mesh_connect_timeout = Duration::from_secs(5);
    });
    let addr = serve(router(ctl.clone())).await;
    let view = create(&ctl, json!({})).await;
    let id = &view.session.id;
    let open = CommandRequest {
        session_id: Some(id.clone()),
        command: "open".to_owned(),
        args_json: json!({ "url": "about:blank" }).to_string(),
        timeout_ms: 0,
    };
    assert!(ctl.execute(open.clone()).await.ok);
    let path = socket_path(&view.live_view_url, "stream");
    let mut person = dial(addr, &path, &[]).await.unwrap();

    person
        .send(Message::Text(
            json!({ "type": "input_mouse", "eventType": "mousePressed", "x": 10, "y": 10 })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let taken = async {
        while ctl.session(id).unwrap().control_mode != ControlMode::HumanControl {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    timeout(TICK, taken).await.unwrap();
    drop(person);
    let released = async {
        while ctl.session(id).unwrap().control_mode != ControlMode::AgentActive {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    timeout(TICK, released).await.unwrap();
    assert!(ctl.execute(open.clone()).await.ok);

    let mut person = dial(addr, &path, &[]).await.unwrap();
    assert!(session_action(&ctl, id, "takeover").await.ok);
    let refused = ctl.execute(open.clone()).await.error.unwrap();
    assert_eq!(refused.code, ErrorCode::HumanTakeoverActive);
    person
        .send(Message::Text(
            json!({ "type": "input_mouse", "eventType": "mousePressed", "x": 12, "y": 12 })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    drop(person);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        ctl.session(id).unwrap().control_mode,
        ControlMode::HumanControl
    );
    let still_refused = ctl.execute(open.clone()).await.error.unwrap();
    assert_eq!(still_refused.code, ErrorCode::HumanTakeoverActive);
    assert!(session_action(&ctl, id, "release").await.ok);
    assert!(ctl.execute(open).await.ok);

    let mut person = dial(addr, &path, &[]).await.unwrap();
    assert!(session_action(&ctl, id, "read_only").await.ok);
    let ended = timeout(TICK, person.next()).await.unwrap();
    assert!(!matches!(
        ended,
        Some(Ok(Message::Text(_) | Message::Binary(_)))
    ));

    dial(addr, &path, &[]).await.unwrap();
    let (uri, token_read_only) = backend.seen().pop().unwrap();
    assert!(uri.ends_with("?ro=1") && token_read_only);
    drop(mesh_http);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bootstrapped_node_registers_and_serves_live_views() {
    use clap::Parser;

    let ctl = control_plane_with(None, |c| {
        c.mesh_connect_timeout = Duration::from_secs(5);
        c.local_executor = None;
    });
    let gateway =
        vanta_ctl::start_mesh_server(ctl.clone(), "127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = serve(router(ctl.clone())).await;
    let request = json!({
        "ssh_target": "root@203.0.113.7", "node_name": "vps-1", "zone": "eu",
        "ctl_endpoint": format!("localhost:{}", gateway.local_addr().port()),
        "binary_url": "https://dl.example.com/vanta-node", "binary_sha256": "ab".repeat(32),
    })
    .to_string();
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let request = format!(
        "POST /v1/nodes/bootstrap-script HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{request}",
        request.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).await.unwrap();
    let body: Value = serde_json::from_str(reply.split_once("\r\n\r\n").unwrap().1).unwrap();
    let script = body["script"].as_str().unwrap();

    let assigned = |name: &str| {
        let line = script.lines().find_map(|l| l.strip_prefix(name)).unwrap();
        line.trim_start_matches('=').trim_matches('\'').to_owned()
    };
    let jwt_secret = assigned("JWT_SECRET=");
    assert_ne!(
        jwt_secret.as_bytes(),
        SECRET,
        "nodes must not share the master secret"
    );
    let dir = tempfile::tempdir().unwrap();
    for name in ["node.crt", "node.key", "ctl.crt"] {
        let quoted = script.split_once(&format!("/tls/{name} 0640 vanta '"));
        let pem = quoted.unwrap().1.split_once('\'').unwrap().0;
        std::fs::write(dir.path().join(name), pem).unwrap();
    }
    let exec = script
        .lines()
        .find_map(|l| l.strip_prefix("ExecStart="))
        .unwrap();
    let exec = exec
        .replace("${VANTA_WEBRTC_PUBLIC_IP}", &assigned("PUBLIC_IP="))
        .replace("/etc/vanta/tls", dir.path().to_str().unwrap())
        .replace("--bind 0.0.0.0:10001", "--bind 0.0.0.0:0")
        .replace("--listen-port 10000", "--listen-port 0");
    let env = [
        "--api-token",
        &assigned("API_TOKEN="),
        "--jwt-secret",
        &jwt_secret,
    ];
    let Commands::Serve(args) = Cli::try_parse_from(exec.split(' ').chain(env))
        .unwrap()
        .command;
    let mut config = args.into_node_config();
    config.check_exposure().unwrap();
    config.jail_root = dir.path().join("jail");
    assert_eq!(
        config.webrtc_public_ip,
        Some("203.0.113.7".parse().unwrap())
    );

    let runtime = NodeRuntime::new_for_testing(config).unwrap();
    let mesh = ctl_link::start_mesh_server(&runtime).unwrap().unwrap();
    let server = NodeServer::bind(runtime.clone()).await.unwrap();
    let registration =
        ctl_link::start_registration(&runtime, Some(mesh.local_addr()), server.local_addr())
            .unwrap()
            .unwrap();
    let registered = async {
        while ctl.node("vps-1").is_err() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    timeout(TICK, registered).await.unwrap();

    let view = create(&ctl, json!({ "vps_target": "vps-1" })).await;
    let path = socket_path(&view.live_view_url, "stream");
    dial(addr, &path, &[]).await.expect("live view on loopback");

    let port = server.local_addr().port();
    register(
        &ctl,
        "vps-1",
        &format!("127.0.0.1:{}", mesh.local_addr().port()),
        &format!("203.0.113.7:{port}"),
    );
    dial(addr, &path, &[]).await.expect("live view by tunnel");

    registration.abort();
    server.shutdown().await;
    mesh.shutdown().await.unwrap();
    gateway.shutdown().await.unwrap();
    runtime.shutdown().await;
}

#[tokio::test]
async fn viewer_input_keeps_a_session_alive_and_takes_control() {
    let (_backend, http) = Backend::start().await;
    let ctl = control_plane_with(None, |c| c.mesh_connect_timeout = Duration::from_secs(5));
    let mesh = mesh_node(&ctl, "vps-1");
    register(&ctl, "vps-1", &mesh.local_addr().to_string(), &http);
    let addr = serve(router(ctl.clone())).await;
    let options = json!({ "vps_target": "vps-1", "idle_timeout_secs": 2 });
    let view = create(&ctl, options).await;
    let id = &view.session.id;
    let session = || ctl.session(id).unwrap();
    let live = |state| !matches!(state, SessionState::Closed | SessionState::Draining);

    let path = socket_path(&view.live_view_url, "stream");
    let mut person = dial(addr, &path, &[]).await.unwrap();
    let mut send = async |message: Value| {
        let message = Message::text(message.to_string());
        person.send(message.clone()).await.unwrap();

        assert_eq!(
            next(&mut person).await,
            Message::text(format!("node:{message}"))
        );
    };
    let mouse = |event: &str| json!({ "type": "input_mouse", "eventType": event, "x": 1, "y": 1 });

    send(mouse("mouseMoved")).await;
    assert_eq!(session().control_mode, ControlMode::AgentActive);
    for event in ["mousePressed", "mouseReleased"].repeat(4) {
        send(mouse(event)).await;
        assert!(live(session().state));
        assert_eq!(session().control_mode, ControlMode::HumanControl);
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    assert!(live(session().state), "closed under a person's hands");
    send(json!({ "type": "release_control" })).await;
    let released = async {
        while session().control_mode != ControlMode::AgentActive {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    timeout(TICK, released).await.unwrap();
    send(mouse("mousePressed")).await;
    assert_eq!(session().control_mode, ControlMode::HumanControl);

    let stopped = Instant::now();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    send(json!({ "type": "ack", "seq": 1 })).await;
    assert!(live(session().state), "closed too early");
    let closed = async {
        while session().state != SessionState::Closed {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    timeout(TICK, closed).await.unwrap();
    let after = stopped.elapsed();
    assert!(
        (Duration::from_millis(1900)..Duration::from_millis(3500)).contains(&after),
        "{after:?}"
    );
}

#[tokio::test]
async fn a_writable_webrtc_viewer_keeps_a_session_alive() {
    let (_backend, http) = Backend::start().await;
    let ctl = control_plane(Some(http));
    let addr = serve(router(ctl.clone())).await;
    let mut sockets = Vec::new();
    let mut ids = Vec::new();
    for read_only in [false, true] {
        let view = create(&ctl, json!({ "idle_timeout_secs": 1 })).await;
        let link = if read_only {
            &view.read_only_url
        } else {
            &view.live_view_url
        };
        let socket = dial(addr, &socket_path(link, "rtc"), &[]).await;
        sockets.push(socket.unwrap());
        ids.push(view.session.id);
    }
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let state = |i: usize| ctl.session(&ids[i]).unwrap().state;
    assert_ne!(state(0), SessionState::Closed, "its input is not seen here");
    assert_eq!(state(1), SessionState::Closed, "watching is not using");
    sockets.clear();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(state(0), SessionState::Closed);
}
