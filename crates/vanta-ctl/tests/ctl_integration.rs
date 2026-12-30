use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::ServiceExt;
use vanta_ctl::{ControlPlane, ControlPlaneConfig, router, start_mesh_server};
use vanta_mcp::{McpCommandExecutor, async_trait};
use vanta_mesh::*;
use vanta_policy::{ActionPolicyConfig, DefaultAction};
use vanta_proto::*;
use vanta_store::HbStore;
use vanta_vault::{SessionTokenClaims, TokenSigner, VaultKey};

const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
const LOCK: &str = "window.VANTA_LIVE_VIEW_READ_ONLY=true;window.KERNEL_LIVE_VIEW_READ_ONLY=true;";

#[derive(Clone, Default)]
struct FakeBrowser(Arc<Mutex<Vec<CommandRequest>>>);

impl FakeBrowser {
    fn run(&self, request: CommandRequest) -> CommandResponse {
        let data = json!({ "ran": request.command, "args": request.args_json }).to_string();
        self.0.lock().unwrap().push(request);
        CommandResponse::ok(data, 1)
    }

    fn commands(&self) -> Vec<String> {
        let log = self.0.lock().unwrap();
        log.iter().map(|r| r.command.clone()).collect()
    }
}

#[async_trait]
impl McpCommandExecutor for FakeBrowser {
    async fn execute(&self, request: CommandRequest) -> CommandResponse {
        self.run(request)
    }
}

impl MeshHandler for FakeBrowser {
    async fn handle_request(
        &self,
        peer: &MeshPeer,
        request: MeshRequest,
    ) -> Result<MeshResponse, VantaError> {
        assert!(peer.certificate().is_some());
        match request {
            MeshRequest::ExecCommand(command) => Ok(MeshResponse::ExecCommand(self.run(command))),
            _ => Err(VantaError::new(ErrorCode::InvalidArgument, "unexpected")),
        }
    }
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    text: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or_else(|e| panic!("{e}: {}", self.text))
    }

    #[track_caller]
    fn expect(self, status: StatusCode) -> Self {
        assert_eq!(self.status, status, "{}", self.text);
        self
    }

    fn header(&self, name: &str) -> &str {
        self.headers.get(name).map_or("", |v| v.to_str().unwrap())
    }
}

struct Server {
    ctl: Arc<ControlPlane>,
    app: Router,
}

impl Server {
    fn new(adjust: impl FnOnce(&mut ControlPlaneConfig)) -> Self {
        let mut config = ControlPlaneConfig::new(SECRET, VaultKey::from_bytes([7; 32]));

        config.mesh_connect_timeout = Duration::from_millis(200);
        adjust(&mut config);
        let ctl = ControlPlane::new(HbStore::open_in_memory().unwrap(), config).unwrap();
        let app = router(ctl.clone());
        Self { ctl, app }
    }

    fn local() -> (Self, FakeBrowser) {
        let browser = FakeBrowser::default();
        let server = Self::new(|c| c.local_executor = Some(Arc::new(browser.clone())));
        (server, browser)
    }

    async fn send(&self, method: Method, uri: &str, headers: &[(&str, &str)], body: &str) -> Reply {
        let mut request = Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request.body(Body::from(body.to_owned())).unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let (parts, body) = response.into_parts();
        let bytes = body.collect().await.unwrap().to_bytes();
        Reply {
            status: parts.status,
            headers: parts.headers,
            text: String::from_utf8(bytes.to_vec()).unwrap(),
        }
    }

    async fn get(&self, uri: &str) -> Reply {
        self.send(Method::GET, uri, &[], "").await
    }

    async fn delete(&self, uri: &str) -> Reply {
        self.send(Method::DELETE, uri, &[], "").await
    }

    async fn post(&self, uri: &str, body: Value) -> Reply {
        let headers = [
            ("content-type", "application/json"),
            ("accept", "application/json, text/event-stream"),
            ("host", "127.0.0.1"),
        ];
        self.send(Method::POST, uri, &headers, &body.to_string())
            .await
    }

    async fn put(&self, uri: &str, body: Value) -> Reply {
        let headers = [("content-type", "application/json")];
        self.send(Method::PUT, uri, &headers, &body.to_string())
            .await
    }

    async fn register(&self, id: &str, endpoint: &str) -> Reply {
        let node = json!({
            "id": id, "zone": "us-east", "endpoint": endpoint, "ram_total_mb": 16_000,
            "engines": ["chrome", "blood-browser"],
        });
        self.post("/v1/nodes/register", node).await
    }

    async fn create(&self, body: Value) -> Value {
        self.post("/v1/sessions", body)
            .await
            .expect(StatusCode::CREATED)
            .json()
    }

    async fn rpc(&self, method: &str, params: Value) -> Value {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        self.post("/mcp", body).await.expect(StatusCode::OK).json()
    }
}

fn allowing(actions: &[&str]) -> ActionPolicyConfig {
    ActionPolicyConfig {
        default: Some(DefaultAction::Allow),
        allow: actions.iter().map(|a| (*a).to_owned()).collect(),
        ..ActionPolicyConfig::default()
    }
}

fn text(value: &Value) -> &str {
    value
        .as_str()
        .unwrap_or_else(|| panic!("not a string: {value}"))
}

fn session_id(created: &Value) -> &str {
    text(&created["session"]["id"])
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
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
async fn healthz_and_metrics_work_over_tcp() {
    let (server, _) = Server::local();
    server.create(json!({})).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = server.app.clone();
    tokio::spawn(async move { axum::serve(listener, app).await });

    let fetch = async |path: &str| {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let request = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).await.unwrap();
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
        reply.split_once("\r\n\r\n").unwrap().1.to_owned()
    };
    let health: Value = serde_json::from_str(&fetch("/healthz").await).unwrap();
    assert_eq!(
        health,
        json!({ "ok": true, "nodes": 0, "sessions": 1, "schema_version": 1 })
    );
    let metrics = fetch("/metrics").await;
    assert!(metrics.contains("# TYPE vanta_telemetry_events_published_total counter"));
    assert!(metrics.contains(r#"category="lifecycle"} 1"#), "{metrics}");
    assert!(fetch("/v1/sessions").await.contains("\"sessions\""));
}

#[tokio::test]
async fn sessions_default_to_chrome_and_land_on_a_healthy_node() {
    let server = Server::new(|_| {});
    server
        .post("/v1/sessions", json!({}))
        .await
        .expect(StatusCode::SERVICE_UNAVAILABLE);
    server
        .register("vps-1", "10.0.0.1:10000")
        .await
        .expect(StatusCode::OK);

    let created = server.create(json!({})).await;
    let id = session_id(&created);
    assert_eq!(created["session"]["engine"], "chrome");
    assert_eq!(created["session"]["node_id"], "vps-1");
    assert!(text(&created["live_view_url"]).starts_with(&format!("/s/{id}?t=")));
    assert!(text(&created["read_only_url"]).starts_with(&format!("/s/{id}?ro=1&t=")));

    let bare = server.send(Method::POST, "/v1/sessions", &[], "").await;
    assert_eq!(bare.json()["session"]["engine"], "chrome");

    let listed = server.get("/v1/sessions").await.json();
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 2);
    let detail = server.get(&format!("/v1/sessions/{id}")).await.json();
    assert_eq!(detail["session"], created["session"]);
    server
        .get("/v1/sessions/nope")
        .await
        .expect(StatusCode::NOT_FOUND);

    for bad in [
        json!({ "engine": "netscape" }),
        json!({ "profil": "typo" }),
        json!({ "viewport": { "width": 0, "height": 1 } }),
        json!({ "profile": "../etc" }),
    ] {
        let reply = server.post("/v1/sessions", bad).await;
        reply.expect(StatusCode::BAD_REQUEST);
    }
    server
        .post("/v1/sessions", json!({ "vps_target": "vps-9" }))
        .await
        .expect(StatusCode::NOT_FOUND);
    server
        .post(
            "/v1/sessions",
            json!({ "engine": "blood-browser", "render_mode": "headful" }),
        )
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn a_burst_of_sessions_spreads_before_nodes_report_back() {
    let server = Server::new(|_| {});
    server
        .register("a", "10.0.0.1:1")
        .await
        .expect(StatusCode::OK);
    server
        .register("b", "10.0.0.2:1")
        .await
        .expect(StatusCode::OK);
    let mut nodes = Vec::new();
    for _ in 0..4 {
        let created = server.create(json!({})).await;
        nodes.push(text(&created["session"]["node_id"]).to_owned());
    }
    nodes.sort();
    assert_eq!(nodes, ["a", "a", "b", "b"]);
}

#[tokio::test]
async fn one_writer_per_profile() {
    let server = Server::new(|c| {
        c.local_executor = Some(Arc::new(FakeBrowser::default()));
        c.action_policy = allowing(&["profile.delete"]);
    });
    let writer = json!({ "profile_name": "work", "profile_mode": "read-write" });
    let first = server.create(writer.clone()).await;
    assert_eq!(first["session"]["fencing_token"], 1);

    let refused = server
        .post("/v1/sessions", writer.clone())
        .await
        .expect(StatusCode::CONFLICT);
    assert_eq!(refused.json()["error"]["code"], "lease_conflict");

    assert_eq!(server.ctl.sessions().unwrap().len(), 1);
    server
        .create(json!({ "profile": "work", "profile_mode": "read-only" }))
        .await;
    server
        .post(
            "/v1/sessions",
            json!({ "profile": "none", "profile_mode": "fork" }),
        )
        .await
        .expect(StatusCode::NOT_FOUND);

    let lease = json!({ "session_id": "sync-job", "ttl_ms": 1000 });
    server
        .post("/v1/profiles/work/lease", lease.clone())
        .await
        .expect(StatusCode::CONFLICT);
    server
        .post(
            "/v1/profiles/work/lease",
            json!({ "session_id": session_id(&first) }),
        )
        .await
        .expect(StatusCode::CONFLICT);
    server
        .delete("/v1/profiles/work")
        .await
        .expect(StatusCode::CONFLICT);

    let path = format!("/v1/sessions/{}", session_id(&first));
    let closed = server.delete(&path).await.expect(StatusCode::OK).json();
    assert_eq!(closed["state"], "closed");
    server.delete(&path).await.expect(StatusCode::OK);
    let second = server.create(writer).await;
    assert_eq!(second["session"]["fencing_token"], 2);

    server
        .delete(&format!("/v1/sessions/{}", session_id(&second)))
        .await
        .expect(StatusCode::OK);
    let leased = server.post("/v1/profiles/work/lease", lease).await.json();
    assert_eq!(leased["fencing_token"], 3);
    assert_eq!(leased["lease_holder_sid"], "sync-job");
    let listed = server.get("/v1/profiles").await.json();
    assert_eq!(listed["profiles"][0]["name"], "work");
}

#[tokio::test]
async fn live_view_rejects_bad_tokens() {
    let (server, _) = Server::local();
    let created = server.create(json!({})).await;
    let other = server.create(json!({})).await;
    let id = session_id(&created);
    let other_url = text(&other["live_view_url"]);
    let other_token = other_url.split_once("?t=").unwrap().1;

    let expired = SessionTokenClaims {
        exp: now_secs() - 1,
        ..claims(id)
    };
    let forged = TokenSigner::hs256(&[9; 32])
        .unwrap()
        .sign(&claims(id))
        .unwrap();
    let foreign_issuer = SessionTokenClaims {
        iss: "someone".into(),
        ..claims(id)
    };
    for token in [
        "",
        "garbage",
        &forged,
        &sign(&expired),
        &sign(&foreign_issuer),
    ] {
        let reply = server.get(&format!("/s/{id}?t={token}")).await;
        assert!(!reply.text.contains("<html"));
        reply.expect(StatusCode::UNAUTHORIZED);
    }
    server
        .get(&format!("/s/{id}"))
        .await
        .expect(StatusCode::UNAUTHORIZED);

    server
        .get(&format!("/s/{id}?t={other_token}"))
        .await
        .expect(StatusCode::FORBIDDEN);
    let wrong_scope = SessionTokenClaims {
        scope: "cdp".into(),
        ..claims(id)
    };
    server
        .get(&format!("/s/{id}?t={}", sign(&wrong_scope)))
        .await
        .expect(StatusCode::FORBIDDEN);

    let good = sign(&claims(id));
    server
        .get(&format!("/s/{id}?t={good}"))
        .await
        .expect(StatusCode::OK);
    server
        .get(&format!("/s/{id}?token={good}"))
        .await
        .expect(StatusCode::OK);
    let bearer = format!("Bearer {good}");
    server
        .send(
            Method::GET,
            &format!("/s/{id}"),
            &[("authorization", &bearer)],
            "",
        )
        .await
        .expect(StatusCode::OK);
    server
        .delete(&format!("/v1/sessions/{id}"))
        .await
        .expect(StatusCode::OK);
    server
        .get(&format!("/s/{id}?t={good}"))
        .await
        .expect(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn live_view_is_the_bare_viewer_page() {
    let (server, _) = Server::local();
    let chrome = server.create(json!({ "render_mode": "headful" })).await;
    let page = server
        .get(text(&chrome["live_view_url"]))
        .await
        .expect(StatusCode::OK);
    assert_eq!(page.text, vanta_viewer::WEBRTC_VIEWER_HTML);
    assert_eq!(page.header("content-type"), "text/html; charset=utf-8");
    assert_eq!(page.header("x-vanta-read-only"), "false");
    assert_eq!(page.header("cache-control"), "no-store");

    let blood = server.create(json!({ "engine": "blood-browser" })).await;
    let page = server.get(text(&blood["live_view_url"])).await;
    assert_eq!(page.text, vanta_viewer::BARE_CANVAS_VIEWER_HTML);
}

#[tokio::test]
async fn read_only_is_decided_by_the_server() {
    let (server, _) = Server::local();
    let created = server.create(json!({ "render_mode": "headful" })).await;
    let read_only_url = text(&created["read_only_url"]).to_owned();
    let locked_session = server.create(json!({ "read_only": true })).await;
    let writable_url = text(&created["live_view_url"]);
    for url in [
        read_only_url.clone(),
        read_only_url.replace("ro=1&", ""),
        read_only_url.replace("ro=1", "ro=0&readOnly=false"),
        format!("{writable_url}&readOnly=true"),
        text(&locked_session["live_view_url"]).to_owned(),
    ] {
        let page = server.get(&url).await.expect(StatusCode::OK);
        assert_eq!(page.header("x-vanta-read-only"), "true", "{url}");
        assert!(page.text.contains(LOCK), "{url}");
    }
    let page = server.get(writable_url).await;
    assert!(!page.text.contains(LOCK));

    let exec = format!("/v1/sessions/{}/exec", session_id(&locked_session));
    server
        .post(
            &exec,
            json!({ "command": "click", "args": { "target": "@e1" } }),
        )
        .await
        .expect(StatusCode::FORBIDDEN);
    server
        .post(&exec, json!({ "command": "snapshot" }))
        .await
        .expect(StatusCode::OK);
}

#[tokio::test]
async fn live_view_checks_the_embedding_page() {
    let server = Server::new(|c| {
        c.allow_origins = vec!["https://app.example.com".into()];
        c.local_executor = Some(Arc::new(FakeBrowser::default()));
    });
    let created = server.create(json!({})).await;
    let url = text(&created["live_view_url"]);
    let ok = StatusCode::OK;
    let no = StatusCode::FORBIDDEN;
    for (headers, expected) in [
        (vec![("origin", "https://app.example.com")], ok),
        (vec![("referer", "https://app.example.com/page?x")], ok),
        (
            vec![("referer", "http://hb.test/s/x"), ("host", "hb.test")],
            ok,
        ),
        (vec![("origin", "https://evil.com")], no),
        (vec![("origin", "null")], no),
        (
            vec![("referer", "https://evil.com/https://app.example.com")],
            no,
        ),
        (
            vec![
                ("origin", "https://app.example.com"),
                ("referer", "https://evil.com/"),
            ],
            no,
        ),
    ] {
        let reply = server.send(Method::GET, url, &headers, "").await;
        assert_eq!(reply.status, expected, "{headers:?}");
    }
    let page = server.get(url).await;
    assert_eq!(
        page.header("content-security-policy"),
        "frame-ancestors 'self' https://app.example.com"
    );
}

#[tokio::test]
async fn api_needs_its_token_and_a_trusted_origin() {
    let server = Server::new(|c| c.api_token = Some("s3cret".into()));
    for uri in ["/v1/sessions", "/v1/nodes", "/v1/profiles", "/v1/flows"] {
        server.get(uri).await.expect(StatusCode::UNAUTHORIZED);
        for (token, expected) in [
            ("Bearer s3cret", StatusCode::OK),
            ("Bearer s3cret2", StatusCode::UNAUTHORIZED),
        ] {
            let headers = [("authorization", token), ("host", "ctl.example.com")];
            server
                .send(Method::GET, uri, &headers, "")
                .await
                .expect(expected);
        }
    }
    let ping = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" });
    server
        .post("/mcp", ping.clone())
        .await
        .expect(StatusCode::UNAUTHORIZED);
    server.get("/healthz").await.expect(StatusCode::OK);

    let open = Server::new(|_| {});
    for (mut headers, expected) in [
        (vec![("host", "127.0.0.1:8443"), ("x", "y")], StatusCode::OK),
        (
            vec![("host", "127.0.0.1:8443"), ("origin", "https://evil.com")],
            StatusCode::FORBIDDEN,
        ),
        (
            vec![("host", "evil.com"), ("origin", "http://evil.com")],
            StatusCode::FORBIDDEN,
        ),
    ] {
        headers.push(("content-type", "application/json"));
        headers.push(("accept", "application/json, text/event-stream"));
        let reply = open
            .send(Method::POST, "/mcp", &headers, &ping.to_string())
            .await;
        assert_eq!(reply.status, expected, "{headers:?}");
    }
}

#[tokio::test]
async fn nodes_register_report_and_go_stale() {
    let server = Server::new(|c| {
        c.node_stale_after_ms = 1000;
        c.action_policy = allowing(&["vps.remove"]);
    });
    server
        .register("vps-1", "10.0.0.1:10000")
        .await
        .expect(StatusCode::OK);
    server
        .register("bad", "nowhere")
        .await
        .expect(StatusCode::BAD_REQUEST);
    server
        .register("local", "10.0.0.1:1")
        .await
        .expect(StatusCode::BAD_REQUEST);

    let beat = json!({ "health": "degraded", "ram_free_mb": 1000, "active_sessions": 3 });
    let node = server
        .post("/v1/nodes/vps-1/heartbeat", beat.clone())
        .await
        .expect(StatusCode::OK)
        .json();
    assert_eq!(node["health"], "degraded");
    assert_eq!(node["ram_used_mb"], 15_000);
    server
        .post("/v1/nodes/vps-2/heartbeat", beat)
        .await
        .expect(StatusCode::NOT_FOUND);
    server
        .post("/v1/sessions", json!({}))
        .await
        .expect(StatusCode::SERVICE_UNAVAILABLE);

    server
        .post("/v1/nodes/vps-1/heartbeat", json!({ "ram_used_mb": 0 }))
        .await
        .expect(StatusCode::OK);
    let session = server.create(json!({ "profile": "p" })).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let nodes = server.get("/v1/nodes").await.json();
    assert_eq!(nodes["nodes"][0]["health"], "offline");
    server
        .post("/v1/sessions", json!({}))
        .await
        .expect(StatusCode::SERVICE_UNAVAILABLE);

    server
        .delete("/v1/nodes/vps-1")
        .await
        .expect(StatusCode::CONFLICT);
    server
        .delete("/v1/nodes/vps-1?force=true")
        .await
        .expect(StatusCode::NO_CONTENT);
    server
        .delete("/v1/nodes/vps-1")
        .await
        .expect(StatusCode::NOT_FOUND);
    let lost = server.ctl.session(session_id(&session)).unwrap();
    assert_eq!(lost.state, SessionState::Failed);
    let profile = server.ctl.store().get_profile_meta("p").unwrap().unwrap();
    assert_eq!(profile.lease_holder_sid, None);
}

#[tokio::test]
async fn bootstrap_script_is_validated() {
    let server = Server::new(|c| c.mesh_names.push("ctl.example.com".into()));
    let request = json!({
        "ssh_target": "root@203.0.113.7", "node_name": "vps-1", "zone": "eu",
        "ctl_endpoint": "ctl.example.com:10000",
        "binary_url": "https://dl.example.com/vanta-node", "binary_sha256": "ab".repeat(32),
    });
    let reply = server
        .post("/v1/nodes/bootstrap-script", request.clone())
        .await
        .expect(StatusCode::OK);
    assert_eq!(reply.header("cache-control"), "no-store");
    let made = reply.json();
    assert!(text(&made["script"]).starts_with("#!/usr/bin/env bash"));
    assert!(text(&made["script"]).contains("--name vps-1 --zone eu"));
    assert!(!text(&made["script"]).contains("--headful"));
    let mut headful = request.clone();
    headful["headful"] = json!(true);
    let headful = server.post("/v1/nodes/bootstrap-script", headful).await;
    let headful = headful.expect(StatusCode::OK).json();
    assert!(text(&headful["script"]).contains(" --headful --display :1 "));
    assert_eq!(
        made["ssh_argv"],
        json!(["ssh", "--", "root@203.0.113.7", "bash -s"])
    );

    for (field, bad) in [
        ("ssh_target", "-oProxyCommand=x@y"),
        ("node_name", "a;reboot"),
        ("zone", "$(id)"),
        ("binary_url", "http://dl.example.com/x"),
        ("ctl_endpoint", "unknown.example.com:10000"),
    ] {
        let mut request = request.clone();
        request[field] = bad.into();
        let reply = server.post("/v1/nodes/bootstrap-script", request).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{field}");
    }
}

#[tokio::test]
async fn commands_reach_a_remote_node_over_the_mesh() {
    let server = Server::new(|_| {});
    let browser = FakeBrowser::default();
    let identity = server.ctl.issue_node_identity("vps-1").unwrap();
    let trust = PeerTrust::Ca(vec![
        NodeIdentity::from_pem(server.ctl.mesh_ca_pem(), identity.key_pem())
            .unwrap()
            .cert_der(),
    ]);
    let loopback = "127.0.0.1:0".parse().unwrap();
    let node_config =
        |identity| MeshServerConfig::new(loopback, identity, ClientAuth::Required(trust.clone()));
    let node = MeshServer::bind(node_config(identity), browser.clone()).unwrap();

    let gateway = start_mesh_server(server.ctl.clone(), loopback).unwrap();
    let dial = |name: &str| {
        let identity = server.ctl.issue_node_identity(name).unwrap();
        let config = MeshClientConfig::new(gateway.local_addr(), "localhost", trust.clone());
        MeshClient::connect(config.with_identity(identity))
    };
    let info = NodeInfo {
        id: "vps-1".into(),
        name: "vps-1".into(),
        zone: "eu".into(),
        endpoint: format!("0.0.0.0:{}", node.local_addr().port()),
        health: NodeHealth::Healthy,
        engines: vec![EngineKind::Chrome],
        supports_headful: true,
        warm_chrome_slots: 1,
        total_ram_mb: 8000,
        free_ram_mb: 8000,
        cpu_cores: 4,
        active_sessions: 0,
        tags: vec![],
        last_heartbeat_ms: 0,
    };
    let impostor = dial("vps-2").await.unwrap();
    let refused = impostor.register_node(info.clone()).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::AuthFailed);
    let link = dial("vps-1").await.unwrap();
    assert_eq!(link.register_node(info).await.unwrap().node_id, "vps-1");
    let beat = NodeHeartbeat {
        node_id: "vps-1".into(),
        seq: 4,
        sent_at_ms: 0,
        health: NodeHealth::Healthy,
        free_ram_mb: 7000,
        active_sessions: 0,
        warm_chrome_slots: 1,
    };
    assert_eq!(link.heartbeat(beat).await.unwrap().seq, 4);
    assert_eq!(server.ctl.node("vps-1").unwrap().ram_used_mb, 1000);

    let created = server.create(json!({ "profile": "p" })).await;
    let id = session_id(&created);
    let exec = format!("/v1/sessions/{id}/exec");
    let open = json!({ "command": "open", "args": { "url": "https://example.com" } });
    let reply = server.post(&exec, open).await.expect(StatusCode::OK).json();
    assert_eq!(reply["ok"], true);
    assert!(text(&reply["data_json"]).contains("https://example.com"));
    assert_eq!(browser.0.lock().unwrap()[0].session_id.as_deref(), Some(id));
    assert_eq!(server.ctl.session(id).unwrap().state, SessionState::Active);

    server
        .post(
            &exec,
            json!({ "command": "cookies", "args": { "action": "clear" } }),
        )
        .await
        .expect(StatusCode::FORBIDDEN);
    server
        .post(&exec, json!({ "command": "plugin" }))
        .await
        .expect(StatusCode::NOT_FOUND);
    assert_eq!(browser.commands(), ["open"]);

    server
        .delete(&format!("/v1/sessions/{id}"))
        .await
        .expect(StatusCode::OK);

    assert_eq!(browser.commands(), ["open", "state", "close"]);
    server
        .post(&exec, json!({ "command": "snapshot" }))
        .await
        .expect(StatusCode::NOT_FOUND);
    node.shutdown().await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn flows_are_stored_without_credentials() {
    let server = Server::new(|c| c.action_policy = allowing(&["flow.delete"]));
    let flow = |header: &str, value: &str| {
        json!({
            "version": 1, "name": "login", "description": null, "origin": null, "params": [],
            "steps": [{
                "id": "s1", "method": "GET", "url_template": "https://example.com/{{q}}",
                "headers": [{ "name": header, "value": value }],
                "body_template": null, "content_type": null, "expected_status": 200,
            }],
            "stripped_telemetry_count": 0, "redacted_credential_count": 0,
        })
    };
    server
        .post("/v1/flows", flow("Authorization", "Bearer abc"))
        .await
        .expect(StatusCode::BAD_REQUEST);
    let good = flow("Authorization", "Bearer {{token}}");
    server
        .post("/v1/flows", good.clone())
        .await
        .expect(StatusCode::CREATED);
    assert_eq!(server.get("/v1/flows/login").await.json(), good);
    assert_eq!(server.get("/v1/flows").await.json()["flows"], json!([good]));
    server
        .delete("/v1/flows/login")
        .await
        .expect(StatusCode::NO_CONTENT);
    server
        .get("/v1/flows/login")
        .await
        .expect(StatusCode::NOT_FOUND);
    server
        .delete("/v1/flows/login")
        .await
        .expect(StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn mcp_serves_tools_and_resources() {
    let (server, browser) = Server::local();
    let init = server
        .rpc(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25", "capabilities": {},
                "clientInfo": { "name": "test", "version": "1" },
            }),
        )
        .await;
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(init["result"]["serverInfo"]["name"], "vanta");
    let note = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
    server
        .post("/mcp", note.clone())
        .await
        .expect(StatusCode::ACCEPTED);
    server
        .send(
            Method::POST,
            "/mcp",
            &[
                ("mcp-protocol-version", "1999-01-01"),
                ("host", "127.0.0.1"),
                ("content-type", "application/json"),
                ("accept", "application/json, text/event-stream"),
            ],
            r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
        )
        .await
        .expect(StatusCode::BAD_REQUEST);
    server
        .send(Method::GET, "/mcp", &[("host", "127.0.0.1")], "")
        .await
        .expect(StatusCode::METHOD_NOT_ALLOWED);

    let listed = server.rpc("tools/list", json!({})).await;
    let tools = listed["result"]["tools"].as_array().unwrap();
    assert!(tools.len() >= 50, "only {} tools", tools.len());
    assert!(!tools.iter().any(|t| text(&t["name"]).contains("plugin")));

    let call = json!({ "name": "open", "arguments": { "url": "https://example.com" } });
    let opened = server.rpc("tools/call", call).await;
    assert_eq!(opened["result"]["isError"], false, "{opened}");
    assert_eq!(opened["result"]["structuredContent"]["ran"], "open");

    let read = server
        .rpc("resources/read", json!({ "uri": "vanta://sessions" }))
        .await;
    let content = text(&read["result"]["contents"][0]["text"]);
    let sessions: Value = serde_json::from_str(content).unwrap();
    assert_eq!(sessions["sessions"][0]["engine"], "chrome");
    let id = text(&sessions["sessions"][0]["id"]).to_owned();
    for uri in [
        "vanta://sessions/active/snapshot".to_owned(),
        format!("vanta://sessions/{id}/snapshot"),
    ] {
        let read = server.rpc("resources/read", json!({ "uri": uri })).await;
        assert!(read["error"].is_null(), "{read}");
    }
    assert_eq!(browser.commands(), ["open", "snapshot", "snapshot"]);

    let session = |args: Value| json!({ "name": "session", "arguments": args });
    let made = server
        .rpc(
            "tools/call",
            session(json!({ "action": "create", "engine": "blood-browser" })),
        )
        .await;
    let made = &made["result"]["structuredContent"];
    assert_eq!(made["session"]["engine"], "blood-browser");
    server
        .get(text(&made["live_view_url"]))
        .await
        .expect(StatusCode::OK);
    let closed = server
        .rpc(
            "tools/call",
            session(json!({ "action": "close", "id": id })),
        )
        .await;
    assert_eq!(closed["result"]["structuredContent"]["state"], "closed");
    let unknown = server
        .rpc("tools/call", session(json!({ "action": "hibernate" })))
        .await;
    assert_eq!(unknown["result"]["isError"], true);
}

#[tokio::test]
async fn state_survives_a_restart_and_a_wrong_vault_key_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ctl.db");
    let start = |key: u8| {
        let mut config = ControlPlaneConfig::new(SECRET, VaultKey::from_bytes([key; 32]));
        config.local_executor = Some(Arc::new(FakeBrowser::default()));
        ControlPlane::new(HbStore::open(&path).unwrap(), config)
    };
    let first = start(1).unwrap();
    let request = serde_json::from_value(json!({ "profile": "p" })).unwrap();
    let created = first.create_session(request).await.unwrap();
    let ca = first.mesh_ca_pem().to_owned();
    drop(first);

    let error = start(2).map(|_| ()).unwrap_err();
    assert_eq!(error.code, ErrorCode::AuthFailed);

    let second = start(1).unwrap();
    assert_eq!(second.mesh_ca_pem(), ca);
    let session = second.live_session(&created.session.id).unwrap();
    assert_eq!(session, created.session);
}

#[tokio::test]
async fn control_plane_names_cannot_be_registered() {
    let server = Server::new(|c| {
        c.mesh_names
            .extend(["ctl.example.com".into(), "203.0.113.9".into()]);
    });
    for name in [
        "vanta-ctl",
        "localhost",
        "local",
        "VANTA-CTL",
        "Local",
        "localhost.",
        "role-ctl.hb.internal",
        "ctl.example.com",
        "203.0.113.9",
    ] {
        let reply = server.register(name, "10.0.0.1:1").await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{name}");

        let node = json!({
            "id": "vps-1", "name": name, "endpoint": "10.0.0.1:1", "ram_total_mb": 1,
        });
        let reply = server.post("/v1/nodes/register", node).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{name}");
        assert!(server.ctl.issue_node_identity(name).is_err(), "{name}");
        let bootstrap = json!({
            "ssh_target": "root@203.0.113.7", "node_name": name, "zone": "eu",
            "ctl_endpoint": "ctl.example.com:10000",
            "binary_url": "https://dl.example.com/vanta-node", "binary_sha256": "ab".repeat(32),
        });
        let reply = server.post("/v1/nodes/bootstrap-script", bootstrap).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{name}");
    }
    assert!(server.ctl.nodes().unwrap().is_empty());
    let worker = server.ctl.issue_node_identity("vps-1").unwrap();
    assert_eq!(
        MeshRole::of_certificate(&worker.cert_der()),
        Some(MeshRole::WorkerNode)
    );
}

#[tokio::test]
async fn forbidden_destinations_never_reach_a_browser() {
    let (server, browser) = Server::local();
    let created = server.create(json!({})).await;
    let exec = format!("/v1/sessions/{}/exec", session_id(&created));
    let blocked = [
        "http://169.254.169.254/latest/meta-data/",
        "http://127.0.0.1/admin",
        "http://localhost:8443/v1/sessions",
        "http://2130706433/",
        "http://[::ffff:127.0.0.1]/",
        "http://10.0.0.1/",
        "file:///etc/shadow",
    ];
    for url in blocked {
        for body in [
            json!({ "command": "open", "args": { "url": url } }),
            json!({ "command": "fetch", "args": { "url": url } }),
            json!({ "command": "read", "args": { "url": url } }),
            json!({ "command": "tab", "args": { "action": "new", "url": url } }),
            json!({ "command": "diff", "args": { "kind": "url", "baseline": url } }),
            json!({ "command": "batch", "args": { "steps": [
                { "command": "snapshot" },
                { "command": "batch", "args": { "steps": [
                    { "command": "open", "args": { "url": url } },
                ] } },
            ] } }),
        ] {
            let reply = server.post(&exec, body.clone()).await;
            assert_eq!(reply.status, StatusCode::FORBIDDEN, "{body}");
        }
        let call = json!({ "name": "open", "arguments": { "url": url } });
        let reply = server.rpc("tools/call", call).await;
        assert_eq!(reply["result"]["isError"], true, "{url}");
    }
    assert!(browser.commands().is_empty());

    for body in [
        json!({ "command": "open", "args": { "url": "https://example.com/" } }),
        json!({ "command": "open", "args": { "url": "about:blank" } }),
        json!({ "command": "wait", "args": { "url": "**/done" } }),
        json!({ "command": "diff", "args": { "kind": "snapshot", "baseline": "before" } }),
    ] {
        server.post(&exec, body).await.expect(StatusCode::OK);
    }

    let lan = Server::new(|c| {
        c.local_executor = Some(Arc::new(FakeBrowser::default()));
        c.egress.allow_private_networks = true;
    });
    let created = lan.create(json!({})).await;
    let exec = format!("/v1/sessions/{}/exec", session_id(&created));
    for (url, expected) in [
        ("http://10.0.0.1/", StatusCode::OK),
        ("http://169.254.169.254/", StatusCode::FORBIDDEN),
    ] {
        let body = json!({ "command": "open", "args": { "url": url } });
        lan.post(&exec, body).await.expect(expected);
    }
}

#[tokio::test]
async fn read_only_sessions_only_get_read_only_tokens() {
    let (server, _) = Server::local();
    let is_read_only = |url: &Value| {
        let token = text(url).split_once("t=").unwrap().1;
        let verifier = vanta_vault::TokenVerifier::hs256(SECRET).unwrap();
        verifier.verify(token, now_secs()).unwrap().is_read_only()
    };
    let locked = server.create(json!({ "read_only": true })).await;
    let path = format!("/v1/sessions/{}", session_id(&locked));
    for view in [locked.clone(), server.get(&path).await.json()] {
        assert!(is_read_only(&view["live_view_url"]));
        assert!(is_read_only(&view["read_only_url"]));
    }
    let normal = server.create(json!({})).await;
    assert!(!is_read_only(&normal["live_view_url"]));
    assert!(is_read_only(&normal["read_only_url"]));
}

#[tokio::test]
async fn rest_mutations_obey_the_action_policy() {
    let flow = json!({
        "version": 1, "name": "f", "description": null, "origin": null, "params": [],
        "steps": [{
            "id": "s1", "method": "GET", "url_template": "https://example.com/", "headers": [],
            "body_template": null, "content_type": null, "expected_status": 200,
        }],
        "stripped_telemetry_count": 0, "redacted_credential_count": 0,
    });
    let holder = json!({ "session_id": "job", "ttl_ms": 1 });
    let seeded = async |policy: ActionPolicyConfig| {
        let server = Server::new(|c| {
            c.local_executor = Some(Arc::new(FakeBrowser::default()));
            c.action_policy = policy;
        });
        let store = server.ctl.store();
        let key = VaultKey::from_bytes([7; 32]);
        store.put_profile_encrypted("p", &[], &key).unwrap();
        store
            .save_flow(&serde_json::from_value(flow.clone()).unwrap())
            .unwrap();
        server
            .register("vps-policy", "10.0.0.9:10000")
            .await
            .expect(StatusCode::OK);
        server
    };

    let server = seeded(ActionPolicyConfig::default()).await;
    for path in ["/v1/profiles/p", "/v1/flows/f", "/v1/nodes/vps-policy"] {
        let refused = server.delete(path).await.expect(StatusCode::FORBIDDEN);
        assert_eq!(refused.json()["error"]["code"], "policy_denied");
    }
    let lease = "/v1/profiles/p/lease";
    server
        .post(lease, holder.clone())
        .await
        .expect(StatusCode::OK);
    server
        .post("/v1/flows", flow.clone())
        .await
        .expect(StatusCode::CREATED);
    assert!(server.ctl.store().get_profile_meta("p").unwrap().is_some());
    assert!(server.ctl.store().get_flow("f").unwrap().is_some());
    assert!(server.ctl.node("vps-policy").is_ok());

    let server = seeded(allowing(&["profile.delete", "flow.delete", "vps.remove"])).await;
    let created = server.create(json!({})).await;
    let sid = session_id(&created).to_owned();
    server
        .delete(&format!("/v1/sessions/{sid}"))
        .await
        .expect(StatusCode::OK);
    for path in ["/v1/profiles/p", "/v1/flows/f", "/v1/nodes/vps-policy"] {
        server.delete(path).await.expect(StatusCode::NO_CONTENT);
    }

    let server = seeded(ActionPolicyConfig {
        deny: vec![
            "profile".into(),
            "flow".into(),
            "vps".into(),
            "session".into(),
        ],
        ..allowing(&["profile.delete", "flow.delete", "vps.remove"])
    })
    .await;
    let created = server.create(json!({})).await;
    let sid = session_id(&created).to_owned();
    for path in [
        "/v1/profiles/p".to_owned(),
        "/v1/flows/f".to_owned(),
        "/v1/nodes/vps-policy".to_owned(),
        format!("/v1/sessions/{sid}"),
    ] {
        server.delete(&path).await.expect(StatusCode::FORBIDDEN);
    }
    for (path, body) in [(lease, holder), ("/v1/flows", flow.clone())] {
        server.post(path, body).await.expect(StatusCode::FORBIDDEN);
    }
}

#[tokio::test]
async fn fenced_profile_put_rejects_stale_fencing_token_with_conflict() {
    let (server, _) = Server::local();
    let writer = json!({ "profile_name": "acct", "profile_mode": "read-write" });
    let first = server.create(writer.clone()).await;
    let first_sid = session_id(&first).to_owned();
    assert_eq!(first["session"]["fencing_token"], 1);

    let updated = server
        .put(
            "/v1/profiles/acct",
            json!({
                "session_id": first_sid,
                "fencing_token": 1,
                "payload_base64": "aGVsbG8=",
            }),
        )
        .await
        .expect(StatusCode::OK)
        .json();
    assert_eq!(updated["fencing_token"], 1);
    let decrypted = server
        .ctl
        .store()
        .get_profile_decrypted("acct", &VaultKey::from_bytes([7; 32]))
        .unwrap()
        .unwrap();
    assert_eq!(decrypted.plaintext, b"hello");

    server
        .put(
            "/v1/profiles/acct",
            json!({
                "session_id": first_sid,
                "fencing_token": 1,
                "payload_base64": "not-valid-b64!",
            }),
        )
        .await
        .expect(StatusCode::BAD_REQUEST);

    let wrong_tok = server
        .put(
            "/v1/profiles/acct",
            json!({
                "session_id": first_sid,
                "fencing_token": 99,
                "payload_base64": "d29ybGQ=",
            }),
        )
        .await
        .expect(StatusCode::CONFLICT);
    assert_eq!(wrong_tok.json()["error"]["code"], "lease_conflict");

    server
        .delete(&format!("/v1/sessions/{first_sid}"))
        .await
        .expect(StatusCode::OK);
    let second = server.create(writer).await;
    let second_sid = session_id(&second).to_owned();
    assert_eq!(second["session"]["fencing_token"], 2);

    let stale = server
        .put(
            "/v1/profiles/acct",
            json!({
                "session_id": first_sid,
                "fencing_token": 1,
                "payload_base64": "c3RhbGU=",
            }),
        )
        .await
        .expect(StatusCode::CONFLICT);
    assert_eq!(stale.json()["error"]["code"], "lease_conflict");

    server
        .put(
            "/v1/profiles/acct",
            json!({
                "session_id": second_sid,
                "fencing_token": 2,
                "payload_base64": "d29ybGQ=",
            }),
        )
        .await
        .expect(StatusCode::OK);
    let decrypted = server
        .ctl
        .store()
        .get_profile_decrypted("acct", &VaultKey::from_bytes([7; 32]))
        .unwrap()
        .unwrap();
    assert_eq!(decrypted.plaintext, b"world");
}

#[derive(Clone, Default)]
struct FakeNode {
    log: Arc<Mutex<Vec<MeshRequest>>>,
    fail_create: bool,

    hang: bool,
    started: Arc<tokio::sync::Notify>,
}

impl FakeNode {
    fn take(&self) -> Vec<MeshRequest> {
        std::mem::take(&mut self.log.lock().unwrap())
    }

    async fn serve(&self, server: &Server, port: u16) -> MeshServer {
        let ca = server.ctl.issue_node_identity("vps-1").unwrap();
        let ca = NodeIdentity::from_pem(server.ctl.mesh_ca_pem(), ca.key_pem()).unwrap();
        let trust = PeerTrust::Ca(vec![ca.cert_der()]);

        for _ in 0..100 {
            let identity = server.ctl.issue_node_identity("vps-1").unwrap();
            let auth = ClientAuth::Required(trust.clone());
            let mut config = MeshServerConfig::new(([127, 0, 0, 1], port).into(), identity, auth);
            config.drain_timeout = Duration::from_millis(50);
            if let Ok(mesh) = MeshServer::bind(config, self.clone()) {
                return mesh;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("cannot bind port {port}");
    }
}

impl MeshHandler for FakeNode {
    async fn handle_request(
        &self,
        _peer: &MeshPeer,
        request: MeshRequest,
    ) -> Result<MeshResponse, VantaError> {
        self.log.lock().unwrap().push(request);
        self.started.notify_one();
        if self.hang {
            std::future::pending::<()>().await;
        }
        Ok(MeshResponse::ExecCommand(CommandResponse::ok("1", 1)))
    }

    async fn create_session(
        &self,
        _peer: &MeshPeer,
        request: CreateSessionMeshRequest,
    ) -> Result<MeshResponse, VantaError> {
        let session_id = request.session_id.clone();
        self.log
            .lock()
            .unwrap()
            .push(MeshRequest::CreateSession(request));
        if self.fail_create {
            return Err(VantaError::new(ErrorCode::LimitExceeded, "no room"));
        }
        Ok(MeshResponse::SessionCreated {
            session_id,
            ready: true,
        })
    }

    async fn close_session(
        &self,
        _peer: &MeshPeer,
        request: CloseSessionMeshRequest,
    ) -> Result<MeshResponse, VantaError> {
        let session_id = request.session_id.clone();
        self.log
            .lock()
            .unwrap()
            .push(MeshRequest::CloseSession(request));
        Ok(MeshResponse::SessionClosed { session_id })
    }
}

#[tokio::test]
async fn sessions_start_and_stop_on_their_node() {
    let server = Server::new(|c| c.mesh_connect_timeout = Duration::from_secs(5));
    let node = FakeNode::default();
    let mesh = node.serve(&server, 0).await;
    let endpoint = mesh.local_addr().to_string();
    server
        .register("vps-1", &endpoint)
        .await
        .expect(StatusCode::OK);

    let created = server
        .create(json!({ "profile": "work", "user_agent": "test/1" }))
        .await;
    let id = session_id(&created);

    assert_eq!(created["session"]["state"], "ready");
    let [MeshRequest::CreateSession(sent)] = &node.take()[..] else {
        panic!("the node was not asked to create exactly one session");
    };
    assert_eq!(sent.session_id, id);
    assert_eq!(sent.fencing_token, 1);
    assert_eq!(sent.config, server.ctl.session(id).unwrap().config);
    assert_eq!(sent.config.user_agent.as_deref(), Some("test/1"));

    let path = format!("/v1/sessions/{id}");
    let closed = server.delete(&path).await.expect(StatusCode::OK).json();
    assert_eq!(closed["state"], "closed");
    let close = CloseSessionMeshRequest {
        session_id: id.to_owned(),
        fencing_token: 1,
    };
    let log = node.take();
    let [MeshRequest::ExecCommand(save), closing] = &log[..] else {
        panic!("{log:?}");
    };
    assert_eq!(save.command, "state");
    assert_eq!(*closing, MeshRequest::CloseSession(close));
}

#[tokio::test]
async fn a_session_its_node_refuses_is_not_left_open() {
    let server = Server::new(|c| c.mesh_connect_timeout = Duration::from_secs(5));
    let node = FakeNode {
        fail_create: true,
        ..FakeNode::default()
    };
    let mesh = node.serve(&server, 0).await;
    let endpoint = mesh.local_addr().to_string();
    server
        .register("vps-1", &endpoint)
        .await
        .expect(StatusCode::OK);
    let refused = server
        .post("/v1/sessions", json!({ "profile": "work" }))
        .await
        .expect(StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(refused.json()["error"]["message"], "no room");
    let sessions = server.ctl.sessions().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].state, SessionState::Failed);
    let profile = server.ctl.store().get_profile_meta("work").unwrap();
    assert_eq!(profile.unwrap().lease_holder_sid, None);
}

async fn run_through_a_restart(command: &str, args: Value) -> (StatusCode, usize) {
    let server = Server::new(|c| c.mesh_connect_timeout = Duration::from_secs(5));
    let hanging = FakeNode {
        hang: true,
        ..FakeNode::default()
    };
    let dying = hanging.serve(&server, 0).await;
    let port = dying.local_addr().port();
    server
        .register("vps-1", &format!("127.0.0.1:{port}"))
        .await
        .expect(StatusCode::OK);

    let created = server.create(json!({})).await;
    assert_eq!(created["session"]["state"], "ready");
    hanging.take();

    let exec = format!("/v1/sessions/{}/exec", session_id(&created));
    let healthy = FakeNode::default();
    let body = json!({ "command": command, "args": args });
    let (reply, _reborn) = tokio::join!(server.post(&exec, body), async {
        hanging.started.notified().await;
        dying.shutdown().await.unwrap();
        healthy.serve(&server, port).await
    });
    assert_eq!(hanging.take().len(), 1, "{command}");
    (reply.status, healthy.take().len())
}

#[tokio::test]
async fn only_read_only_commands_are_repeated_after_a_dropped_connection() {
    let mut cases = tokio::task::JoinSet::new();
    for (command, args, repeated) in [
        ("snapshot", json!({}), true),
        ("get", json!({ "kind": "title" }), true),
        ("screenshot", json!({ "path": "/tmp/x.png" }), false),
        ("click", json!({ "target": "@e1" }), false),
        ("fill", json!({ "target": "@e1", "value": "x" }), false),
        (
            "find",
            json!({ "by": "role", "value": "button", "action": "click" }),
            false,
        ),
        ("proc", json!({ "action": "list" }), false),
        ("fs", json!({ "action": "write", "path": "/tmp/x" }), false),
        ("record", json!({ "action": "start" }), false),
    ] {
        cases.spawn(async move {
            let expected = if repeated {
                (StatusCode::OK, 1)
            } else {
                (StatusCode::BAD_GATEWAY, 0)
            };
            let outcome = run_through_a_restart(command, args).await;
            assert_eq!(outcome, expected, "{command}");
        });
    }
    while let Some(case) = cases.join_next().await {
        case.unwrap();
    }
}

#[tokio::test]
async fn a_node_that_was_down_still_hears_of_its_session_first() {
    let server = Server::new(|_| {});
    let node = FakeNode::default();
    let mesh = node.serve(&server, 0).await;
    let port = mesh.local_addr().port();
    mesh.shutdown().await.unwrap();
    server
        .register("vps-1", &format!("127.0.0.1:{port}"))
        .await
        .expect(StatusCode::OK);
    let created = server.create(json!({})).await;
    assert_eq!(created["session"]["state"], "booting");
    let exec = format!("/v1/sessions/{}/exec", session_id(&created));
    let snapshot = json!({ "command": "snapshot" });
    let down = server.post(&exec, snapshot.clone()).await;
    assert!(down.status.is_server_error());

    let _mesh = node.serve(&server, port).await;
    for _ in 0..2 {
        server
            .post(&exec, snapshot.clone())
            .await
            .expect(StatusCode::OK);
    }
    let log = node.take();
    assert!(
        matches!(
            &log[..],
            [
                MeshRequest::CreateSession(_),
                MeshRequest::ExecCommand(_),
                MeshRequest::ExecCommand(_)
            ]
        ),
        "{log:?}"
    );
}

#[tokio::test]
async fn idle_sessions_are_closed_and_free_their_profile() {
    let server = Server::new(|c| c.mesh_connect_timeout = Duration::from_secs(5));
    let node = FakeNode::default();
    let mesh = node.serve(&server, 0).await;
    let endpoint = mesh.local_addr().to_string();
    server
        .register("vps-1", &endpoint)
        .await
        .expect(StatusCode::OK);
    let options = json!({ "profile": "work", "idle_timeout_secs": 2 });
    let before_ms = i64::try_from(now_secs() * 1000).unwrap();
    let created = server.create(options.clone()).await;
    let id = session_id(&created);
    let lease = server.ctl.store().get_profile_meta("work").unwrap();
    let ttl_ms = lease.unwrap().lease_expires_at_ms.unwrap() - before_ms;
    assert!((60_000..70_000).contains(&ttl_ms), "{ttl_ms}");
    server
        .post("/v1/sessions", options.clone())
        .await
        .expect(StatusCode::CONFLICT);

    let exec = format!("/v1/sessions/{id}/exec");
    for _ in 0..2 {
        tokio::time::sleep(Duration::from_millis(1300)).await;
        let get = json!({ "command": "get", "args": { "kind": "url" } });
        server.post(&exec, get).await.expect(StatusCode::OK);
    }
    assert_eq!(server.ctl.session(id).unwrap().state, SessionState::Active);
    node.take();

    tokio::time::sleep(Duration::from_millis(3500)).await;
    assert_eq!(server.ctl.session(id).unwrap().state, SessionState::Closed);
    let log = node.take();
    assert!(
        matches!(log.last(), Some(MeshRequest::CloseSession(c)) if c.session_id == id),
        "the browser still runs: {log:?}"
    );
    let lease = server.ctl.store().get_profile_meta("work").unwrap();
    assert_eq!(lease.unwrap().lease_holder_sid, None);
    server.create(options).await;
}

#[tokio::test]
async fn a_session_is_not_idle_while_a_command_runs() {
    let server = Server::new(|c| c.mesh_connect_timeout = Duration::from_secs(5));
    let node = FakeNode {
        hang: true,
        ..FakeNode::default()
    };
    let mesh = node.serve(&server, 0).await;
    let endpoint = mesh.local_addr().to_string();
    server
        .register("vps-1", &endpoint)
        .await
        .expect(StatusCode::OK);
    let created = server.create(json!({ "idle_timeout_secs": 1 })).await;
    let id = session_id(&created);
    let exec = format!("/v1/sessions/{id}/exec");
    let slow = json!({ "command": "get", "args": { "kind": "url" }, "timeout_ms": 60_000 });
    let running = server.post(&exec, slow);
    assert!(
        tokio::time::timeout(Duration::from_millis(2500), running)
            .await
            .is_err()
    );
    assert_eq!(server.ctl.session(id).unwrap().state, SessionState::Ready);

    for bad in [0, u64::MAX] {
        server
            .post("/v1/sessions", json!({ "idle_timeout_secs": bad }))
            .await
            .expect(StatusCode::BAD_REQUEST);
    }
}

#[tokio::test]
async fn proxy_credentials_reach_the_node_but_not_the_api() {
    let server = Server::new(|c| {
        c.mesh_connect_timeout = Duration::from_secs(5);
        c.action_policy = allowing(&["session"]);
    });
    let node = FakeNode::default();
    let mesh = node.serve(&server, 0).await;
    let endpoint = mesh.local_addr().to_string();
    server
        .register("vps-1", &endpoint)
        .await
        .expect(StatusCode::OK);
    let proxy = "http://ann:hunter2@proxy.example:8080";
    let created = server.create(json!({ "proxy_url": proxy })).await;
    let id = session_id(&created).to_owned();
    let [MeshRequest::CreateSession(sent)] = &node.take()[..] else {
        panic!("the node was not asked to create exactly one session");
    };
    assert_eq!(sent.config.proxy_url.as_deref(), Some(proxy));

    let path = format!("/v1/sessions/{id}");
    let mut replies = vec![
        created.to_string(),
        server.get("/v1/sessions").await.text,
        server.get(&path).await.text,
    ];
    for action in ["list", "info", "url", "takeover", "release", "hibernate"] {
        let action = json!({ "command": "session", "args": { "action": action } });
        let reply = server.post(&format!("{path}/exec"), action).await;
        replies.push(reply.text);
    }
    replies.push(server.delete(&path).await.expect(StatusCode::OK).text);
    for reply in &replies {
        assert!(
            !reply.contains("hunter2") && !reply.contains("ann"),
            "{reply}"
        );
    }
    for reply in &replies[..3] {
        assert!(reply.contains("http://***@proxy.example:8080"), "{reply}");
    }
}

#[derive(Clone)]
struct ControlNode {
    asked: Arc<Mutex<Vec<CommandRequest>>>,
    confirmations: Arc<tokio::sync::Semaphore>,
    refuse: Arc<std::sync::atomic::AtomicBool>,
}

impl MeshHandler for ControlNode {
    async fn handle_request(
        &self,
        _peer: &MeshPeer,
        request: MeshRequest,
    ) -> Result<MeshResponse, VantaError> {
        let MeshRequest::ExecCommand(command) = request else {
            panic!("unexpected {request:?}");
        };
        self.asked.lock().unwrap().push(command);
        self.confirmations.acquire().await.unwrap().forget();
        let response = if self.refuse.load(std::sync::atomic::Ordering::SeqCst) {
            CommandResponse::err(VantaError::new(ErrorCode::NotReady, "not now"), 0)
        } else {
            CommandResponse::ok("{}", 0)
        };
        Ok(MeshResponse::ExecCommand(response))
    }

    async fn create_session(
        &self,
        _peer: &MeshPeer,
        request: CreateSessionMeshRequest,
    ) -> Result<MeshResponse, VantaError> {
        Ok(MeshResponse::SessionCreated {
            session_id: request.session_id,
            ready: true,
        })
    }
}

#[tokio::test]
async fn control_changes_only_once_the_node_has_confirmed() {
    let server = Server::new(|c| {
        c.mesh_connect_timeout = Duration::from_secs(5);
        c.action_policy = allowing(&["session"]);
    });
    let node = ControlNode {
        asked: Arc::default(),
        confirmations: Arc::new(tokio::sync::Semaphore::new(0)),
        refuse: Arc::default(),
    };
    let identity = server.ctl.issue_node_identity("vps-1").unwrap();
    let ca = NodeIdentity::from_pem(server.ctl.mesh_ca_pem(), identity.key_pem()).unwrap();
    let auth = ClientAuth::Required(PeerTrust::Ca(vec![ca.cert_der()]));
    let config = MeshServerConfig::new(([127, 0, 0, 1], 0).into(), identity, auth);
    let mesh = MeshServer::bind(config, node.clone()).unwrap();
    server
        .register("vps-1", &mesh.local_addr().to_string())
        .await
        .expect(StatusCode::OK);
    let created = server.create(json!({})).await;
    let id = session_id(&created);
    let mode = || server.ctl.session(id).unwrap().control_mode;
    let exec = format!("/v1/sessions/{id}/exec");
    let ask = |action: &str| {
        let body = json!({ "command": "session", "args": { "action": action } });
        let exec = exec.clone();
        let server = &server;
        async move { server.post(&exec, body).await }
    };

    node.refuse.store(true, std::sync::atomic::Ordering::SeqCst);
    for action in ["takeover", "read_only"] {
        node.confirmations.add_permits(1);
        let refused = ask(action).await;
        assert_eq!(refused.json()["error"]["message"], "not now", "{action}");
        assert_eq!(mode(), ControlMode::AgentActive);
    }
    assert!(!server.ctl.session(id).unwrap().read_only);
    node.refuse
        .store(false, std::sync::atomic::Ordering::SeqCst);
    node.asked.lock().unwrap().clear();

    for (action, before, after) in [
        (
            "takeover",
            ControlMode::AgentActive,
            ControlMode::HumanControl,
        ),
        (
            "release",
            ControlMode::HumanControl,
            ControlMode::AgentActive,
        ),
        (
            "read_only",
            ControlMode::AgentActive,
            ControlMode::ReadOnlyLocked,
        ),
    ] {
        let mut asking = std::pin::pin!(ask(action));
        let early = tokio::time::timeout(Duration::from_millis(300), &mut asking).await;
        assert!(early.is_err(), "{action} did not wait for the node");
        {
            let asked = std::mem::take(&mut *node.asked.lock().unwrap());
            let [command] = &asked[..] else {
                panic!("{action}: {asked:?}");
            };
            assert_eq!(command.session_id.as_deref(), Some(id));
            assert_eq!(command.command, "session");
            assert_eq!(command.args_json, json!({ "action": action }).to_string());
        }
        assert_eq!(mode(), before, "{action} was saved too early");
        node.confirmations.add_permits(1);
        let reply = asking.await.expect(StatusCode::OK);
        assert!(reply.json()["ok"].as_bool().unwrap());
        assert_eq!(mode(), after, "{action}");
    }

    let other = server.create(json!({})).await;
    let other = session_id(&other);
    mesh.shutdown().await.unwrap();
    for action in ["takeover", "read_only"] {
        let body = json!({ "command": "session", "args": { "action": action } });
        let reply = server
            .post(&format!("/v1/sessions/{other}/exec"), body)
            .await;
        assert!(reply.status.is_server_error(), "{action}: {}", reply.text);
        let session = server.ctl.session(other).unwrap();
        assert_eq!(session.control_mode, ControlMode::AgentActive);
        assert!(!session.read_only);
    }
}
