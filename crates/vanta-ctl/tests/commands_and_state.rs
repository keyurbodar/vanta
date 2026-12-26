use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::ServiceExt;
use vanta_ctl::{ControlPlane, ControlPlaneConfig, RegisterNodeRequest, router};
use vanta_engines::EngineLocator;
use vanta_mcp::McpCommandExecutor;
use vanta_mesh::*;
use vanta_node::{NodeConfig, NodeRuntime};
use vanta_policy::{ActionPolicyConfig, DefaultAction, EgressConfig};
use vanta_proto::*;
use vanta_store::HbStore;
use vanta_vault::VaultKey;

const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
const CHROME_FALLBACK: &str = "/usr/bin/google-chrome-stable";

fn vault_key() -> VaultKey {
    VaultKey::from_bytes([7; 32])
}

struct Ctl {
    ctl: Arc<ControlPlane>,
    app: Router,
}

impl Ctl {
    fn new(adjust: impl FnOnce(&mut ControlPlaneConfig)) -> Self {
        let mut config = ControlPlaneConfig::new(SECRET, vault_key());
        config.egress.allow_private_networks = true;
        config.fetch_private_networks = true;
        config.action_policy = ActionPolicyConfig {
            default: Some(DefaultAction::Allow),
            confirm_destructive: false,
            ..ActionPolicyConfig::default()
        };
        adjust(&mut config);
        let ctl = ControlPlane::new(HbStore::open_in_memory().unwrap(), config).unwrap();
        let app = router(ctl.clone());
        Self { ctl, app }
    }

    async fn send(&self, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "127.0.0.1")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&bytes);
        let json = serde_json::from_str(&text).unwrap_or_else(|_| panic!("{status}: {text}"));
        (status, json)
    }

    async fn exec(&self, id: &str, command: &str, args: Value) -> CommandResponse {
        let body = json!({ "command": command, "args": args, "timeout_ms": 20_000 });
        let (_, reply) = self
            .send("POST", &format!("/v1/sessions/{id}/exec"), body)
            .await;
        serde_json::from_value(reply.clone()).unwrap_or_else(|e| panic!("{command}: {e}: {reply}"))
    }

    async fn run(&self, id: &str, command: &str, args: Value) -> Value {
        let reply = self.exec(id, command, args).await;
        assert!(reply.ok, "{command}: {:?}", reply.error);
        serde_json::from_str(&reply.data_json).unwrap()
    }

    async fn call(&self, tool: &str, arguments: Value) -> Result<Value, Value> {
        let body = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": tool, "arguments": arguments },
        });
        let (_, mut reply) = self.send("POST", "/mcp", body).await;
        if reply["error"].is_object() {
            return Err(reply["error"].take());
        }
        let content = reply["result"]["structuredContent"].take();
        if reply["result"]["isError"] == true {
            Err(content)
        } else {
            Ok(content)
        }
    }

    async fn create(&self, options: Value) -> String {
        let (status, made) = self.send("POST", "/v1/sessions", options).await;
        assert_eq!(status, StatusCode::CREATED, "{made}");
        made["session"]["id"].as_str().unwrap().to_owned()
    }

    async fn close(&self, id: &str) {
        let (status, closed) = self
            .send("DELETE", &format!("/v1/sessions/{id}"), json!({}))
            .await;
        assert_eq!(status, StatusCode::OK, "{closed}");
        assert_eq!(closed["state"], "closed");
    }

    fn add_node(&self, name: &str, handler: impl MeshHandler) -> MeshServer {
        let identity = self.ctl.issue_node_identity(name).unwrap();
        let ca = NodeIdentity::from_pem(self.ctl.mesh_ca_pem(), identity.key_pem()).unwrap();
        let auth = ClientAuth::Required(PeerTrust::Ca(vec![ca.cert_der()]));
        let config = MeshServerConfig::new(([127, 0, 0, 1], 0).into(), identity, auth);
        let mesh = MeshServer::bind(config, handler).unwrap();
        let node: RegisterNodeRequest = serde_json::from_value(json!({
            "id": name, "endpoint": mesh.local_addr().to_string(), "ram_total_mb": 16_000,
            "engines": ["chrome", "blood-browser"],
        }))
        .unwrap();
        self.ctl.register_node(node).unwrap();
        mesh
    }

    fn session(&self, id: &str) -> vanta_store::SessionRecord {
        self.ctl.session(id).unwrap()
    }

    fn profile(&self, name: &str) -> (vanta_store::ProfileMeta, Option<PortableSessionState>) {
        let profile = self
            .ctl
            .store()
            .get_profile_decrypted(name, &vault_key())
            .unwrap()
            .unwrap();
        (
            profile.meta,
            serde_json::from_slice(&profile.plaintext).ok(),
        )
    }
}

async fn website() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = [0; 4096];
                let _ = stream.read(&mut request).await;
                let page = "<!doctype html><title>Shop</title><button id=b>Buy</button>";
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{page}",
                    page.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
            });
        }
    });
    origin
}

fn sample_args(command: &str, site: &str) -> Value {
    match command {
        "open" | "fetch" => json!({ "url": site }),
        "back" | "forward" | "reload" | "read" | "snapshot" | "console" | "errors" | "vitals"
        | "a11y" | "close" | "scroll" | "highlight" | "frame" => json!({}),
        "get" => json!({ "kind": "url" }),
        "is" => json!({ "kind": "visible", "target": "#b" }),
        "click" | "dblclick" | "hover" | "focus" | "check" | "uncheck" | "scrollintoview" => {
            json!({ "target": "#b" })
        }
        "fill" | "type" | "select" => json!({ "target": "#b", "value": "x" }),
        "press" => json!({ "key": "Enter" }),
        "drag" => json!({ "source": "#b", "target": "#b" }),
        "upload" => json!({ "target": "#b", "files": ["f"] }),
        "mouse" => json!({ "action": "move", "x": 1, "y": 1 }),
        "keyboard" => json!({ "action": "insert", "text": "x" }),
        "find" => json!({ "by": "role", "value": "button" }),
        "wait" => json!({ "ms": 1 }),
        "screenshot" | "pdf" => json!({}),
        "download" => json!({ "target": "#b" }),
        "diff" => json!({ "kind": "snapshot" }),
        "cookies" | "clipboard" => json!({ "action": "get" }),
        "storage" => json!({ "kind": "local", "action": "get" }),
        "network" => json!({ "action": "list" }),
        "headers" => json!({ "headers": { "x-test": "1" } }),
        "set" => json!({ "setting": "viewport", "value": "800x600" }),
        "state" => json!({ "action": "save" }),
        "eval" => json!({ "script": "1" }),
        "tab" | "fs" | "proc" | "record" | "session" | "profile" | "auth" | "vps" | "flow"
        | "webmcp" => json!({ "action": "list" }),
        "dialog" => json!({ "action": "dismiss" }),
        "trace" | "profiler" => json!({ "action": "start" }),
        "computer" => json!({ "action": "screenshot" }),
        "run" | "script" => json!({ "script": "return 1" }),
        "batch" => json!({ "steps": [{ "command": "get", "args": { "kind": "url" } }] }),
        other => panic!("no sample arguments for the new command '{other}'"),
    }
}

fn assert_handled(command: &str, surface: &str, error: &str) {
    for refusal in [
        "send it to",
        "control plane's",
        "control-plane command",
        "unknown command",
        "unknown MCP tool",
        "is not a browser command",
        "actions are:",
        "unreachable",
    ] {
        assert!(
            !error.contains(refusal),
            "{command} over {surface}: {error}"
        );
    }
}

#[tokio::test]
async fn every_command_reaches_a_handler_over_http_and_mcp() {
    let ctl = Ctl::new(|_| {});
    let dir = tempfile::tempdir().unwrap();
    let node = NodeRuntime::new_for_testing(NodeConfig {
        jail_root: dir.path().to_path_buf(),
        egress_config: EgressConfig {
            allow_private_networks: true,
            ..EgressConfig::default()
        },
        ..NodeConfig::default()
    })
    .unwrap();
    let _mesh = ctl.add_node("n1", node);
    let site = website().await;

    let must_work = [
        "open", "fetch", "get", "wait", "headers", "console", "errors", "tab", "fs", "proc",
        "record", "session", "profile", "auth", "vps", "flow", "run", "script", "batch", "close",
    ];

    for spec in COMMAND_CATALOG {
        let name = spec.name;
        let args = sample_args(name, &site);

        let id = ctl.create(json!({})).await;
        let reply = ctl.exec(&id, name, args.clone()).await;
        let error = serde_json::to_string(&reply.error).unwrap();
        assert_handled(name, "HTTP", &error);
        assert!(reply.ok || !must_work.contains(&name), "{name}: {error}");

        ctl.send("DELETE", &format!("/v1/sessions/{id}"), json!({}))
            .await;

        let id = ctl.create(json!({})).await;
        let mut args = args;
        args["session_id"] = json!(id);
        let outcome = ctl.call(name, args.clone()).await;
        if spec.expose_mcp {
            let error = outcome
                .as_ref()
                .err()
                .map_or(String::new(), Value::to_string);
            assert_handled(name, "MCP", &error);
            assert!(
                outcome.is_ok() || !must_work.contains(&name),
                "{name}: {error}"
            );
        } else {
            assert_eq!(name, "auth");
            assert_eq!(outcome.unwrap_err()["code"], -32601);
            let request = CommandRequest {
                session_id: None,
                command: name.to_owned(),
                args_json: sample_args(name, &site).to_string(),
                timeout_ms: 0,
            };
            assert!(ctl.ctl.execute(request).await.ok);
        }
        ctl.send("DELETE", &format!("/v1/sessions/{id}"), json!({}))
            .await;
    }
}

#[tokio::test]
async fn batches_may_mix_browser_and_control_plane_commands() {
    let ctl = Ctl::new(|_| {});
    let _mesh = ctl.add_node("n1", StateNode::default());
    let site = website().await;
    let id = ctl.create(json!({})).await;
    let steps = json!({ "steps": [
        { "command": "open", "args": { "url": site } },
        { "command": "fetch", "args": { "url": site, "headers": { "x-from": "{{prev}}" } } },
        { "command": "session", "args": { "action": "list" } },
    ] });
    let done = ctl.run(&id, "batch", steps).await;
    assert_eq!(done["ok"], true, "{done}");
    assert_eq!(done["results"][1]["status"], 200);
    assert_eq!(done["results"][2]["sessions"][0]["id"], id.as_str());

    let login = json!({ "action": "save", "name": "shop", "password": "hunter2" });
    ctl.run(&id, "auth", login).await;
    let steps = json!({ "session_id": id, "steps": [
        { "command": "auth", "args": { "action": "get", "name": "shop" } },
    ] });
    let leaked = ctl.call("batch", steps).await.unwrap();
    assert_eq!(leaked["ok"], false);
    assert!(!leaked.to_string().contains("hunter2"), "{leaked}");
}

#[tokio::test]
async fn fetch_works_without_a_browser_and_stays_off_private_networks() {
    let site = website().await;
    let open = Ctl::new(|_| {});
    let page = open.call("fetch", json!({ "url": site })).await.unwrap();
    assert_eq!(page["status"], 200);
    assert!(page["body"].as_str().unwrap().contains("Shop"));

    let strict = Ctl::new(|c| c.fetch_private_networks = false);
    let refused = strict.call("fetch", json!({ "url": site })).await;
    assert_eq!(refused.unwrap_err()["code"], "ssrf_blocked");
}

#[tokio::test]
async fn credentials_are_encrypted_and_redacted() {
    let ctl = Ctl::new(|_| {});
    let _mesh = ctl.add_node("n1", StateNode::default());
    let id = ctl.create(json!({})).await;
    let login = json!({
        "action": "save", "name": "shop", "url": "https://shop.example", "username": "ann",
        "password": "hunter2",
    });
    let saved = ctl.run(&id, "auth", login).await;
    let listed = ctl.run(&id, "auth", json!({ "action": "list" })).await;
    assert_eq!(listed["credentials"], json!([saved]));
    assert_eq!(saved["username"], "ann");
    assert_eq!(saved["password"], "[redacted]");
    let got = json!({ "action": "get", "name": "shop" });
    assert_eq!(
        ctl.run(&id, "auth", got.clone()).await["password"],
        "hunter2"
    );

    assert_eq!(ctl.ctl.store().list_vault_names().unwrap().len(), 2);
    for name in ["vanta-ctl:mesh-ca", "mesh-ca"] {
        for action in ["get", "delete"] {
            let args = json!({ "action": action, "name": name });
            assert!(!ctl.exec(&id, "auth", args).await.ok, "{action} {name}");
        }
    }
    ctl.run(&id, "auth", json!({ "action": "delete", "name": "shop" }))
        .await;
    let gone = ctl.exec(&id, "auth", got).await.error.unwrap();
    assert_eq!(gone.code, ErrorCode::NotFound);
}

#[derive(Clone, Default)]
struct StateNode {
    browsers: Arc<Mutex<HashMap<String, (EngineKind, PortableSessionState)>>>,
    refuse_chrome: bool,
    refuse_state: bool,
}

fn blank() -> PortableSessionState {
    PortableSessionState {
        url: "about:blank".to_owned(),
        scroll_x: 0.0,
        scroll_y: 0.0,
        viewport: Viewport::default(),
        cookies: Vec::new(),
        local_storage: Vec::new(),
        session_storage: Vec::new(),
    }
}

fn cookie(name: &str, value: &str) -> CookieEntry {
    CookieEntry {
        name: name.to_owned(),
        value: value.to_owned(),
        domain: "shop.example".to_owned(),
        path: "/".to_owned(),
        expires: -1.0,
        http_only: true,
        secure: true,
        same_site: "Lax".to_owned(),
    }
}

fn entry(value: &str) -> StorageEntry {
    StorageEntry {
        origin: "https://shop.example".to_owned(),
        key: "cart".to_owned(),
        value: value.to_owned(),
    }
}

impl StateNode {
    fn set(&self, id: &str, state: PortableSessionState) {
        self.browsers.lock().unwrap().get_mut(id).unwrap().1 = state;
    }

    fn get(&self, id: &str) -> Option<(EngineKind, PortableSessionState)> {
        self.browsers.lock().unwrap().get(id).cloned()
    }

    fn run(&self, request: &CommandRequest) -> Result<Value, VantaError> {
        let args: Value = serde_json::from_str(&request.args_json).unwrap();
        let mut browsers = self.browsers.lock().unwrap();
        let (_, page) = browsers
            .get_mut(request.session_id.as_deref().unwrap())
            .ok_or_else(|| VantaError::new(ErrorCode::NotReady, "no such browser"))?;
        match (request.command.as_str(), args["action"].as_str()) {
            ("state", Some("save")) => Ok(json!({ "state": page })),
            ("state", Some("load")) if self.refuse_state => {
                Err(VantaError::new(ErrorCode::Timeout, "page did not load"))
            }
            ("state", Some("load")) => {
                let new: PortableSessionState =
                    serde_json::from_value(args["state"].clone()).unwrap();
                page.url = new.url;
                page.session_storage = new.session_storage;
                page.cookies.extend(new.cookies);
                page.local_storage.extend(new.local_storage);
                Ok(json!({}))
            }
            ("open", _) => {
                page.url = args["url"].as_str().unwrap().to_owned();
                Ok(json!(page.url))
            }
            ("get", _) => Ok(json!(page.url)),
            ("session", Some("takeover" | "release" | "read_only")) => Ok(json!({})),
            other => panic!("unexpected {other:?}"),
        }
    }
}

impl MeshHandler for StateNode {
    async fn handle_request(
        &self,
        _peer: &MeshPeer,
        request: MeshRequest,
    ) -> Result<MeshResponse, VantaError> {
        let MeshRequest::ExecCommand(command) = request else {
            panic!("unexpected {request:?}");
        };
        Ok(MeshResponse::ExecCommand(match self.run(&command) {
            Ok(data) => CommandResponse::ok(data.to_string(), 1),
            Err(error) => CommandResponse::err(error, 1),
        }))
    }

    async fn create_session(
        &self,
        _peer: &MeshPeer,
        request: CreateSessionMeshRequest,
    ) -> Result<MeshResponse, VantaError> {
        let (session_id, engine) = (request.session_id, request.config.engine);
        if self.refuse_chrome && engine == EngineKind::Chrome {
            return Err(VantaError::new(
                ErrorCode::LimitExceeded,
                "no room for chrome",
            ));
        }
        let browser = (engine, blank());
        self.browsers
            .lock()
            .unwrap()
            .insert(session_id.clone(), browser);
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
        let session_id = request.session_id;
        match self.browsers.lock().unwrap().remove(&session_id) {
            Some(_) => Ok(MeshResponse::SessionClosed { session_id }),
            None => Err(VantaError::new(ErrorCode::NotFound, "no such browser")),
        }
    }
}

fn shopping() -> PortableSessionState {
    PortableSessionState {
        url: "https://shop.example/cart".to_owned(),
        cookies: vec![cookie("sid", "s3cret")],
        local_storage: vec![entry("3 apples")],
        session_storage: vec![entry("tab")],
        ..blank()
    }
}

#[tokio::test]
async fn escalation_moves_page_state_and_profile_lease() {
    let ctl = Ctl::new(|_| {});
    let node = StateNode::default();
    let _mesh = ctl.add_node("n1", node.clone());
    let old = ctl
        .create(json!({ "engine": "blood-browser", "profile_id": "ann" }))
        .await;
    node.set(&old, shopping());

    let args = json!({ "action": "escalate", "id": old });
    let moved = ctl.call("session", args).await.unwrap();
    let new = moved["session"]["id"].as_str().unwrap();
    assert_eq!(moved["escalated_from"], old.as_str());
    assert_ne!(new, old);
    assert!(moved["live_view_url"].as_str().unwrap().contains(new));
    assert_eq!(node.get(new), Some((EngineKind::Chrome, shopping())));
    assert_eq!(node.get(&old), None);
    assert_eq!(ctl.session(&old).state, SessionState::Closed);
    let target = ctl.session(new);
    assert_eq!(
        (target.engine, target.state),
        (EngineKind::Chrome, SessionState::Active)
    );
    let (profile, _) = ctl.profile("ann");
    assert_eq!(profile.lease_holder_sid.as_deref(), Some(new));
    assert_eq!(profile.fencing_token, target.fencing_token);
    assert_eq!(target.fencing_token, 2);

    ctl.close(new).await;
    let (profile, saved) = ctl.profile("ann");
    assert_eq!(profile.lease_holder_sid, None);
    assert_eq!(saved.unwrap().local_storage, [entry("3 apples")]);

    let chrome = ctl.create(json!({})).await;
    let uri = format!("/v1/sessions/{chrome}/escalate");
    let (status, _) = ctl.send("POST", &uri, json!({})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn a_failed_escalation_leaves_the_session_as_it_was() {
    for (node, code) in [
        (
            StateNode {
                refuse_chrome: true,
                ..StateNode::default()
            },
            "limit_exceeded",
        ),
        (
            StateNode {
                refuse_state: true,
                ..StateNode::default()
            },
            "timeout",
        ),
    ] {
        let ctl = Ctl::new(|_| {});
        let _mesh = ctl.add_node("n1", node.clone());
        let id = ctl
            .create(json!({ "engine": "blood-browser", "profile_id": "ann" }))
            .await;
        node.set(&id, shopping());
        let uri = format!("/v1/sessions/{id}/escalate");
        let (_, failed) = ctl.send("POST", &uri, json!({})).await;
        assert_eq!(failed["error"]["code"], code, "{failed}");

        let expected = Some((EngineKind::BloodBrowser, shopping()));
        assert_eq!(node.get(&id), expected);
        assert_eq!(node.browsers.lock().unwrap().len(), 1, "target not reaped");
        let source = ctl.session(&id);
        assert_eq!(source.state, SessionState::Active);
        let (profile, _) = ctl.profile("ann");
        assert_eq!(profile.lease_holder_sid.as_deref(), Some(id.as_str()));
        assert_eq!(profile.fencing_token, source.fencing_token);
        let others = ctl.ctl.sessions().unwrap();
        let target = others.iter().find(|session| session.id != id).unwrap();
        assert_eq!(target.state, SessionState::Failed);

        let url = ctl.call("get", json!({ "kind": "url" })).await.unwrap();
        assert_eq!(url["result"], "https://shop.example/cart");
    }
}

#[tokio::test]
async fn stale_profile_deltas_are_refused() {
    let ctl = Ctl::new(|_| {});
    let node = StateNode::default();
    let _mesh = ctl.add_node("n1", node.clone());
    let writer = json!({ "profile_id": "ann" });
    let first = ctl.create(writer.clone()).await;
    let put = |session: &str, token: u64, base: u64| {
        json!({
            "session_id": session, "fencing_token": token, "base_version": base,

            "payload_base64": "e30=",
        })
    };
    let uri = "/v1/profiles/ann";
    let stale = |reply: (StatusCode, Value)| {
        assert_eq!(reply.0, StatusCode::CONFLICT, "{}", reply.1);
        assert_eq!(reply.1["error"]["code"], "lease_conflict");
    };
    stale(ctl.send("PUT", uri, put(&first, 1, 9)).await);
    let (status, _) = ctl.send("PUT", uri, put(&first, 1, 1)).await;
    assert_eq!(status, StatusCode::OK);
    stale(ctl.send("PUT", uri, put(&first, 1, 1)).await);

    node.set(&first, shopping());
    ctl.close(&first).await;
    let (profile, state) = ctl.profile("ann");
    assert_eq!((profile.version, state), (2, None));

    let second = ctl.create(writer).await;
    stale(ctl.send("PUT", uri, put(&first, 1, 2)).await);
    let (status, _) = ctl.send("PUT", uri, put(&second, 2, 2)).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn readers_get_the_profile_but_never_write_it() {
    let ctl = Ctl::new(|_| {});
    let node = StateNode::default();
    let _mesh = ctl.add_node("n1", node.clone());
    let writer = ctl.create(json!({ "profile_id": "ann" })).await;
    node.set(&writer, shopping());
    ctl.close(&writer).await;
    let (before, _) = ctl.profile("ann");
    for mode in ["read-only", "fork"] {
        let options = json!({ "profile_id": "ann", "profile_mode": mode });
        let reader = ctl.create(options).await;
        let (_, state) = node.get(&reader).unwrap();
        assert_eq!(state.cookies, shopping().cookies);
        node.set(&reader, blank());
        ctl.close(&reader).await;
        assert_eq!(ctl.profile("ann").0.version, before.version);
    }
}

#[tokio::test]
async fn a_session_without_its_profile_does_not_start() {
    let ctl = Ctl::new(|_| {});
    let node = StateNode::default();
    let mesh = ctl.add_node("n1", node.clone());
    let writer = ctl.create(json!({ "profile_id": "ann" })).await;
    node.set(&writer, shopping());
    ctl.close(&writer).await;
    let before = ctl.profile("ann");
    mesh.shutdown().await.unwrap();

    let broken = StateNode {
        refuse_state: true,
        ..StateNode::default()
    };
    let _mesh = ctl.add_node("n1", broken.clone());
    let (status, _) = ctl
        .send("POST", "/v1/sessions", json!({ "profile_id": "ann" }))
        .await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
    assert!(broken.browsers.lock().unwrap().is_empty());
    let after = ctl.profile("ann");
    assert_eq!(after.0.version, before.0.version);
    assert_eq!(after.0.lease_holder_sid, None);
    assert_eq!(after.1, before.1);
}

fn chrome_binary() -> Option<PathBuf> {
    let named = std::env::var_os("VANTA_CHROME_BIN").map(PathBuf::from);
    let found = named
        .into_iter()
        .chain([PathBuf::from(CHROME_FALLBACK)])
        .find(|path| path.is_file());
    if found.is_none() {
        eprintln!("skipped: no Chrome at VANTA_CHROME_BIN or {CHROME_FALLBACK}");
    }
    found
}

fn real_node(name: &str, dir: &Path, locator: EngineLocator) -> NodeRuntime {
    NodeRuntime::new(NodeConfig {
        node_name: name.to_owned(),
        jail_root: dir.join(name),
        egress_config: EgressConfig {
            allow_private_networks: true,
            ..EgressConfig::default()
        },
        engine_locator: Some(locator),
        no_sandbox: true,
        warm_pool_max: 0,
        ..NodeConfig::default()
    })
    .unwrap()
}

#[tokio::test]
async fn every_advertised_session_action_works_over_http_and_mcp() {
    let ctl = Ctl::new(|_| {});
    let node = StateNode::default();
    let _mesh = ctl.add_node("n1", node.clone());
    for over_mcp in [false, true] {
        let id = ctl.create(json!({ "engine": "blood-browser" })).await;
        let run = async |args: Value| -> Result<Value, Value> {
            if over_mcp {
                return ctl.call("session", args).await;
            }
            let reply = ctl.exec(&id, "session", args).await;
            match reply.error {
                Some(error) => Err(serde_json::to_value(error).unwrap()),
                None => Ok(serde_json::from_str(&reply.data_json).unwrap()),
            }
        };
        let on = |action: &str| json!({ "action": action, "id": id });
        let state = |reply: &Value| reply["session"]["state"].as_str().unwrap().to_owned();

        let listed = run(json!({ "action": "list" })).await.unwrap();
        assert!(!listed["sessions"].as_array().unwrap().is_empty());
        let made = run(json!({ "action": "create" })).await.unwrap();
        let other = made["session"]["id"].as_str().unwrap();
        let close = json!({ "action": "close", "id": other });
        assert_eq!(run(close).await.unwrap()["state"], "closed");
        assert_eq!(state(&run(on("info")).await.unwrap()), "ready");
        let url = run(on("url")).await.unwrap();
        assert!(
            url["url"]
                .as_str()
                .unwrap()
                .contains(&format!("/s/{id}?t="))
        );

        let mut mint = on("mint");
        assert_eq!(run(mint.clone()).await.unwrap()["read_only"], false);
        mint["read_only"] = json!(true);
        mint["ttl_secs"] = json!(60);
        let link = run(mint.clone()).await.unwrap();
        assert_eq!(link["read_only"], true);
        let link = link["url"].as_str().unwrap();
        let request = Request::builder().uri(link).body(Body::empty()).unwrap();
        let page = ctl.app.clone().oneshot(request).await.unwrap();
        assert_eq!(page.status(), StatusCode::OK);
        assert_eq!(page.headers()["x-vanta-read-only"], "true");
        mint["ttl_secs"] = json!(0);
        assert_eq!(run(mint).await.unwrap_err()["code"], "invalid_argument");

        let taken = run(on("takeover")).await.unwrap();
        assert_eq!(taken["session"]["control_mode"], "human-control");
        let open = json!({ "url": "https://shop.example/cart" });
        let refused = ctl.exec(&id, "open", open.clone()).await.error.unwrap();
        assert_eq!(refused.code, ErrorCode::HumanTakeoverActive);
        let looks = ctl.exec(&id, "get", json!({ "kind": "url" })).await;
        assert!(looks.ok, "looking is still allowed");
        run(on("release")).await.unwrap();
        assert!(ctl.exec(&id, "open", open).await.ok);

        node.set(&id, shopping());
        assert_eq!(state(&run(on("hibernate")).await.unwrap()), "hibernated");
        assert_eq!(node.get(&id), None);
        assert_eq!(run(on("hibernate")).await.unwrap_err()["code"], "not_ready");
        assert_eq!(run(on("takeover")).await.unwrap_err()["code"], "not_ready");
        let asleep = ctl.exec(&id, "get", json!({ "kind": "url" })).await;
        assert_eq!(asleep.error.unwrap().code, ErrorCode::NotReady);
        assert_eq!(state(&run(on("resume")).await.unwrap()), "active");
        assert_eq!(node.get(&id), Some((EngineKind::BloodBrowser, shopping())));
        assert_eq!(run(on("resume")).await.unwrap_err()["code"], "not_ready");

        let moved = run(on("escalate")).await.unwrap();
        let new = moved["session"]["id"].as_str().unwrap().to_owned();
        let on = |action: &str| json!({ "action": action, "id": new });

        let run = async |args| ctl.call("session", args).await;
        let locked = run(on("read_only")).await.unwrap();
        assert_eq!(locked["session"]["control_mode"], "read-only-locked");
        assert_eq!(run(on("mint")).await.unwrap()["read_only"], true);
        for action in ["takeover", "read_only"] {
            let mut args = on(action);
            args["read_only"] = json!(false);
            assert_eq!(
                run(args).await.unwrap_err()["code"],
                "read_only_violation",
                "{action}"
            );
        }

        run(on("hibernate")).await.unwrap();
        let awake = run(on("resume")).await.unwrap();
        assert_eq!(awake["session"]["control_mode"], "read-only-locked");
        assert_eq!(run(on("close")).await.unwrap()["state"], "closed");
        assert!(run(on("resume")).await.is_err());
    }

    let names = ctl.ctl.store().list_vault_names().unwrap();
    assert_eq!(names, ["vanta-ctl:mesh-ca"]);
}

#[tokio::test]
async fn a_hibernated_session_frees_its_profile_and_survives_a_failed_resume() {
    let ctl = Ctl::new(|_| {});
    let node = StateNode::default();
    let mesh = ctl.add_node("n1", node.clone());
    let options = json!({ "profile_id": "ann" });
    let id = ctl.create(options.clone()).await;
    node.set(&id, shopping());
    let session = async |action: &str| {
        ctl.call("session", json!({ "action": action, "id": id }))
            .await
    };
    session("hibernate").await.unwrap();
    let (profile, saved) = ctl.profile("ann");
    assert_eq!(profile.lease_holder_sid, None);
    assert_eq!(saved.unwrap().cookies, shopping().cookies);

    let other = ctl.create(options).await;
    assert_eq!(
        session("resume").await.unwrap_err()["code"],
        "lease_conflict"
    );
    assert_eq!(ctl.session(&id).state, SessionState::Hibernated);
    ctl.close(&other).await;

    mesh.shutdown().await.unwrap();
    let broken = StateNode {
        refuse_state: true,
        ..StateNode::default()
    };
    let mesh = ctl.add_node("n1", broken.clone());
    assert_eq!(session("resume").await.unwrap_err()["code"], "timeout");
    assert_eq!(ctl.session(&id).state, SessionState::Hibernated);
    assert!(broken.browsers.lock().unwrap().is_empty());
    assert_eq!(ctl.profile("ann").0.lease_holder_sid, None);
    mesh.shutdown().await.unwrap();

    ctl.ctl.remove_node("n1", false).unwrap();
    let fresh = StateNode::default();
    let _mesh = ctl.add_node("n2", fresh.clone());
    let awake = session("resume").await.unwrap();
    assert_eq!(awake["session"]["node_id"], "n2");
    assert_eq!(fresh.get(&id).unwrap().1.url, shopping().url);
    let (profile, _) = ctl.profile("ann");
    assert_eq!(profile.lease_holder_sid.as_deref(), Some(id.as_str()));
    ctl.close(&id).await;
}

#[tokio::test]
async fn a_real_browser_hibernates_and_resumes() {
    let Some(chrome) = chrome_binary() else {
        return;
    };
    let ctl = Ctl::new(|_| {});
    let dir = tempfile::tempdir().unwrap();
    let locator = EngineLocator::new(vec![]).with_override(EngineKind::Chrome, chrome);
    let node = real_node("n1", dir.path(), locator);
    let _mesh = ctl.add_node("n1", node.clone());
    let page = format!("{}/cart?step=2", website().await);
    let id = ctl.create(json!({ "profile_id": "ann" })).await;
    log_in(&ctl, &id, &page).await;
    ctl.run(&id, "session", json!({ "action": "hibernate" }))
        .await;
    assert_eq!(node.browsers().active_session_count().await, 0);
    ctl.run(&id, "session", json!({ "action": "resume" })).await;
    let script = json!({ "script": "location.href" });
    assert_eq!(ctl.run(&id, "eval", script).await["value"], page.as_str());
    assert_logged_in(&ctl, &id).await;
    ctl.close(&id).await;
    node.shutdown().await;
}

async fn log_in(ctl: &Ctl, id: &str, page: &str) {
    ctl.run(id, "open", json!({ "url": page })).await;
    let cookie = json!({
        "action": "set", "name": "sid", "value": "s3cret", "url": page, "http_only": true,
        "expires": 4_000_000_000_u64,
    });
    ctl.run(id, "cookies", cookie).await;
    let storage = json!({ "kind": "local", "action": "set", "key": "cart", "value": "3 apples" });
    ctl.run(id, "storage", storage).await;
}

async fn assert_logged_in(ctl: &Ctl, id: &str) {
    let cookies = ctl.run(id, "cookies", json!({ "action": "get" })).await;
    let [cookie] = &cookies["cookies"].as_array().unwrap()[..] else {
        panic!("{cookies}");
    };
    assert_eq!(
        (&cookie["name"], &cookie["value"]),
        (&json!("sid"), &json!("s3cret"))
    );
    assert_eq!(cookie["httpOnly"], true);
    let cart = json!({ "kind": "local", "action": "get", "key": "cart" });
    let cart = ctl.run(id, "storage", cart).await;
    assert_eq!(cart["value"], "3 apples");
}

#[tokio::test]
async fn a_profile_moves_from_node_a_to_node_b_in_real_chrome() {
    let Some(chrome) = chrome_binary() else {
        return;
    };
    let ctl = Ctl::new(|_| {});
    let dir = tempfile::tempdir().unwrap();
    let locator = EngineLocator::new(vec![]).with_override(EngineKind::Chrome, chrome);
    let a = real_node("node-a", dir.path(), locator.clone());
    let b = real_node("node-b", dir.path(), locator);
    let _mesh_a = ctl.add_node("node-a", a.clone());
    let _mesh_b = ctl.add_node("node-b", b.clone());
    let page = format!("{}/cart", website().await);

    let first = ctl
        .create(json!({ "profile_id": "ann", "vps_target": "node-a" }))
        .await;
    log_in(&ctl, &first, &page).await;
    ctl.close(&first).await;
    assert_eq!(a.browsers().active_session_count().await, 0);

    let second = ctl
        .create(json!({ "profile_id": "ann", "vps_target": "node-b" }))
        .await;
    assert_eq!(ctl.session(&second).node_id, "node-b");
    assert_eq!(b.browsers().active_session_count().await, 1);
    ctl.run(&second, "open", json!({ "url": page })).await;
    assert_logged_in(&ctl, &second).await;
    ctl.close(&second).await;
    a.shutdown().await;
    b.shutdown().await;
}

fn blood_locator(dir: &Path, chrome: &Path) -> EngineLocator {
    let script = dir.join("blood-browser");
    let text = format!(
        "#!/bin/sh\nfor arg; do case $arg in --port=*) port=${{arg#--port=}};; \
         --user-data-dir=*) profile=$arg;; esac; done\n\
         exec '{}' --headless=new --no-sandbox --remote-debugging-port=$port \
         \"$profile\" about:blank\n",
        chrome.display()
    );
    std::fs::write(&script, text).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    EngineLocator::new(vec![]).with_override(EngineKind::BloodBrowser, script)
}

#[tokio::test]
async fn a_real_browser_escalates_to_real_chrome() {
    let Some(chrome) = chrome_binary() else {
        return;
    };
    let ctl = Ctl::new(|_| {});
    let dir = tempfile::tempdir().unwrap();
    let blood = blood_locator(dir.path(), &chrome);
    let page = format!("{}/cart?step=2", website().await);

    let missing = blood
        .clone()
        .with_override(EngineKind::Chrome, dir.path().join("missing"));
    let node = real_node("n1", dir.path(), missing);
    let mesh = ctl.add_node("n1", node.clone());
    let id = ctl.create(json!({ "engine": "blood-browser" })).await;
    log_in(&ctl, &id, &page).await;
    let uri = format!("/v1/sessions/{id}/escalate");
    let (status, failed) = ctl.send("POST", &uri, json!({})).await;
    assert!(!status.is_success(), "{failed}");
    assert_eq!(ctl.session(&id).state, SessionState::Active);
    assert_logged_in(&ctl, &id).await;
    assert_eq!(node.browsers().active_session_count().await, 1);
    ctl.close(&id).await;
    node.shutdown().await;
    mesh.shutdown().await.unwrap();

    let node = real_node(
        "n1",
        dir.path(),
        blood.with_override(EngineKind::Chrome, chrome),
    );
    let _mesh = ctl.add_node("n1", node.clone());
    let id = ctl.create(json!({ "engine": "blood-browser" })).await;
    log_in(&ctl, &id, &page).await;
    let uri = format!("/v1/sessions/{id}/escalate");
    let (status, moved) = ctl.send("POST", &uri, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    let new = moved["session"]["id"].as_str().unwrap();
    let url = ctl
        .run(new, "eval", json!({ "script": "location.href" }))
        .await;
    assert_eq!(url["value"], page.as_str());
    assert_logged_in(&ctl, new).await;
    assert_eq!(node.browsers().active_session_count().await, 1);
    node.shutdown().await;
}
