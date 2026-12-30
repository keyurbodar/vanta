use clap::Parser;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tempfile::TempDir;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use vanta_cdp_io::FrameMetadata;
use vanta_mesh::{
    ClientAuth, MeshClient, MeshClientConfig, MeshRequest, MeshResponse, MeshServer,
    MeshServerConfig, NodeHeartbeat, NodeIdentity, PeerTrust, ProfileDeltaChunk, ProfileDeltaMeta,
    ProfileDeltaPull,
};
use vanta_node::{Cli, Commands, NodeConfig, NodeRuntime, NodeServer};
use vanta_proto::{CommandRequest, ControlMode, EngineKind, NodeHealth, RenderMode};
use vanta_vault::{SessionTokenClaims, TokenSigner, VaultKey};

async fn spawn_test_server(
    engine: EngineKind,
    render_mode: RenderMode,
    jwt_secret: Option<String>,
) -> (NodeServer, TempDir, String) {
    let dir = TempDir::new().expect("tempdir");
    let config = NodeConfig {
        node_name: "test-node-1".to_string(),
        zone: "us-east".to_string(),
        engine,
        render_mode,
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        jail_root: dir.path().to_path_buf(),
        jwt_secret,
        ..NodeConfig::default()
    };
    let runtime = NodeRuntime::new_for_testing(config).expect("runtime");
    let server = NodeServer::bind(runtime).await.expect("bind server");
    let base_url = format!("http://{}", server.local_addr());
    (server, dir, base_url)
}

#[tokio::test]
async fn healthz_metrics_and_atomic_control_lifecycle() {
    let (server, _dir, base_url) =
        spawn_test_server(EngineKind::Chrome, RenderMode::Headless, None).await;
    let client = reqwest::Client::new();

    let health: Value = client
        .get(format!("{base_url}/healthz"))
        .send()
        .await
        .expect("healthz")
        .json()
        .await
        .expect("healthz json");
    assert_eq!(health["ok"], true);
    assert_eq!(health["engine"], "chrome");
    assert_eq!(health["render_mode"], "headless");
    assert_eq!(health["control_mode"], "agent-active");
    assert_eq!(health["webrtc_stats"]["viewer_count"], 0);
    assert_eq!(health["screencast_stats"]["viewer_count"], 0);
    assert_eq!(health["warm_pool_stats"]["engine"], "chrome");

    let metrics_resp = client
        .get(format!("{base_url}/metrics"))
        .send()
        .await
        .expect("metrics");
    assert_eq!(metrics_resp.status(), 200);
    let metrics_body = metrics_resp.text().await.expect("metrics text");
    assert!(metrics_body.contains("vanta_telemetry_events_published_total"));

    let initial: Value = client
        .get(format!("{base_url}/v1/control"))
        .send()
        .await
        .expect("get control")
        .json()
        .await
        .expect("json");
    assert_eq!(initial["mode"], "agent-active");

    let taken: Value = client
        .post(format!("{base_url}/v1/control/takeover"))
        .send()
        .await
        .expect("takeover")
        .json()
        .await
        .expect("json");
    assert_eq!(taken["mode"], "human-control");
    assert_eq!(
        server.runtime().default_control().mode(),
        ControlMode::HumanControl
    );

    let released: Value = client
        .post(format!("{base_url}/v1/control/release"))
        .send()
        .await
        .expect("release")
        .json()
        .await
        .expect("json");
    assert_eq!(released["mode"], "agent-active");
    assert_eq!(
        server.runtime().default_control().mode(),
        ControlMode::AgentActive
    );

    let locked: Value = client
        .post(format!("{base_url}/v1/control/lock-readonly"))
        .send()
        .await
        .expect("lock")
        .json()
        .await
        .expect("json");
    assert_eq!(locked["mode"], "read-only-locked");
    assert_eq!(
        server.runtime().default_control().mode(),
        ControlMode::ReadOnlyLocked
    );

    let takeover_locked = client
        .post(format!("{base_url}/v1/control/takeover"))
        .send()
        .await
        .expect("takeover after lock");
    assert_eq!(takeover_locked.status(), 403);
    let err_body: Value = takeover_locked.json().await.expect("err json");
    assert_eq!(err_body["code"], "read_only_violation");

    let release_locked = client
        .post(format!("{base_url}/v1/control/release"))
        .send()
        .await
        .expect("release after lock");
    assert_eq!(release_locked.status(), 403);
    let err_body2: Value = release_locked.json().await.expect("err json");
    assert_eq!(err_body2["code"], "read_only_violation");

    server.shutdown().await;
}

#[tokio::test]
async fn live_view_html_selects_webrtc_or_bare_canvas_and_enforces_readonly_and_jwt() {
    let secret = "super-secret-jwt-key-at-least-32-bytes-long!".to_string();
    let (headful_srv, _d1, headful_url) = spawn_test_server(
        EngineKind::Chrome,
        RenderMode::Headful,
        Some(secret.clone()),
    )
    .await;
    let (blood_srv, _d2, blood_url) =
        spawn_test_server(EngineKind::BloodBrowser, RenderMode::Headful, None).await;
    let client = reqwest::Client::new();

    let unauth = client
        .get(format!("{headful_url}/s/sess-1"))
        .send()
        .await
        .expect("unauth");
    assert_eq!(unauth.status(), 401);

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    let signer = TokenSigner::hs256(secret.as_bytes()).expect("signer");
    let token_rw = signer
        .sign(&SessionTokenClaims {
            sid: "sess-1".to_string(),
            read_only: false,
            scope: "live-view".to_string(),
            node_id: "test-node-1".to_string(),
            iat: now.saturating_sub(10),
            exp: now + 300,
            iss: "vanta-ctl".to_string(),
        })
        .expect("sign");

    let html_rw = client
        .get(format!("{headful_url}/s/sess-1?t={token_rw}"))
        .send()
        .await
        .expect("webrtc html")
        .text()
        .await
        .expect("text");
    assert!(html_rw.contains("<video id=\"video\""));
    assert!(html_rw.contains("RTCPeerConnection"));
    assert!(!html_rw.contains("VANTA_LIVE_VIEW_READ_ONLY=true"));

    let html_ro_query = client
        .get(format!("{headful_url}/s/sess-1?t={token_rw}&ro=1"))
        .send()
        .await
        .expect("ro query html")
        .text()
        .await
        .expect("text");
    assert!(html_ro_query.contains("VANTA_LIVE_VIEW_READ_ONLY=true"));

    let html_blood = client
        .get(format!("{blood_url}/s/sess-2"))
        .send()
        .await
        .expect("blood html")
        .text()
        .await
        .expect("text");
    assert!(html_blood.contains("<canvas id=\"viewport\""));
    assert!(!html_blood.contains("VANTA_LIVE_VIEW_READ_ONLY=true"));

    blood_srv.runtime().lock_all_read_only();
    let html_blood_locked = client
        .get(format!("{blood_url}/s/sess-2"))
        .send()
        .await
        .expect("blood locked html")
        .text()
        .await
        .expect("text");
    assert!(html_blood_locked.contains("VANTA_LIVE_VIEW_READ_ONLY=true"));

    headful_srv.shutdown().await;
    blood_srv.shutdown().await;
}

async fn next_stream_event(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> Value {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let msg = ws.next().await.expect("ws stream").expect("ws msg");
            let WsMessage::Text(text) = msg else {
                panic!("expected text event, got {msg:?}");
            };
            let event: Value = serde_json::from_str(&text).expect("event json");
            if event["type"] != "stats" {
                return event;
            }
        }
    })
    .await
    .expect("stream event timeout")
}

#[tokio::test]
async fn stream_ws_activates_capture_delivers_ack_paced_frame_rejects_readonly_and_halts_on_close()
{
    let (server, _dir, _base_url) =
        spawn_test_server(EngineKind::BloodBrowser, RenderMode::Headless, None).await;
    let ws_url = format!("ws://{}/s/sess-stream/stream?ro=1", server.local_addr());

    assert_eq!(server.runtime().screencasts().viewer_count(), 0);
    assert!(server.runtime().screencast_hub("sess-stream").is_none());

    let (mut ws, _) = connect_async(&ws_url).await.expect("connect stream ws");

    for _ in 0..50 {
        if server.runtime().screencasts().viewer_count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(server.runtime().screencasts().viewer_count(), 1);
    assert!(
        server
            .runtime()
            .screencast_hub("sess-stream")
            .is_some_and(|hub| hub.should_capture())
    );

    let seq = server
        .runtime()
        .screencast_hub("sess-stream")
        .expect("hub of the watched session")
        .publish_frame("AAAA".to_string(), FrameMetadata::new(1280, 720));
    assert_eq!(seq, 1);

    // Periodic telemetry can arrive before either the frame or the error.
    let frame_json = next_stream_event(&mut ws).await;
    assert_eq!(frame_json["type"], "frame");
    assert_eq!(frame_json["seq"], 1);
    assert_eq!(frame_json["data"], "AAAA");

    ws.send(WsMessage::Text(
        json!({ "type": "ack", "seq": 1 }).to_string().into(),
    ))
    .await
    .expect("send ack");

    ws.send(WsMessage::Text(
        json!({
            "type": "input_mouse",
            "eventType": "mousePressed",
            "x": 100,
            "y": 200,
            "button": "left",
            "clickCount": 1
        })
        .to_string()
        .into(),
    ))
    .await
    .expect("send mouse");

    let err_json = next_stream_event(&mut ws).await;
    assert_eq!(err_json["type"], "error");
    assert_eq!(err_json["code"], "read_only_violation");

    ws.close(None).await.expect("close ws");
    drop(ws);

    for _ in 0..50 {
        if server.runtime().screencast_hub("sess-stream").is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(server.runtime().screencasts().viewer_count(), 0);
    assert!(server.runtime().screencast_hub("sess-stream").is_none());

    server.shutdown().await;
}

#[tokio::test]
async fn jailed_fs_crud_zip_and_strict_traversal_rejection() {
    let (server, _dir, base_url) =
        spawn_test_server(EngineKind::Chrome, RenderMode::Headless, None).await;
    let client = reqwest::Client::new();

    let mk = client
        .post(format!("{base_url}/v1/fs/mkdir"))
        .json(&json!({ "path": "work/sub", "recursive": true }))
        .send()
        .await
        .expect("mkdir");
    assert_eq!(mk.status(), 200);

    let wr = client
        .post(format!("{base_url}/v1/fs/write"))
        .json(&json!({ "path": "work/sub/hello.txt", "content": "vanta" }))
        .send()
        .await
        .expect("write");
    assert_eq!(wr.status(), 200);

    let rd: Value = client
        .get(format!("{base_url}/v1/fs/read?path=work/sub/hello.txt"))
        .send()
        .await
        .expect("read")
        .json()
        .await
        .expect("json");
    assert_eq!(rd["content"], "vanta");
    assert_eq!(rd["size_bytes"], "vanta".len());

    let ls: Value = client
        .get(format!("{base_url}/v1/fs/list?path=work/sub"))
        .send()
        .await
        .expect("list")
        .json()
        .await
        .expect("json");
    assert_eq!(ls["entries"].as_array().expect("entries").len(), 1);

    let zp = client
        .post(format!("{base_url}/v1/fs/zip"))
        .json(&json!({ "src_dir": "work", "dest_zip": "archive.zip" }))
        .send()
        .await
        .expect("zip");
    assert_eq!(zp.status(), 200);

    let unzp: Value = client
        .post(format!("{base_url}/v1/fs/unzip"))
        .json(&json!({ "src_zip": "archive.zip", "dest_dir": "extracted" }))
        .send()
        .await
        .expect("unzip")
        .json()
        .await
        .expect("json");
    assert!(
        unzp["extracted"]
            .as_array()
            .expect("extracted")
            .iter()
            .any(|v| v == "extracted/sub/hello.txt")
    );

    let mv = client
        .post(format!("{base_url}/v1/fs/move"))
        .json(&json!({ "from": "work/sub/hello.txt", "to": "work/sub/moved.txt" }))
        .send()
        .await
        .expect("move");
    assert_eq!(mv.status(), 200);

    let del = client
        .delete(format!("{base_url}/v1/fs/delete?path=work/sub/moved.txt"))
        .send()
        .await
        .expect("delete");
    assert_eq!(del.status(), 200);

    let escape = client
        .get(format!("{base_url}/v1/fs/read?path=../../etc/passwd"))
        .send()
        .await
        .expect("traversal");
    assert_eq!(escape.status(), 403);
    let err: Value = escape.json().await.expect("err json");
    assert_eq!(err["code"], "policy_denied");

    server.shutdown().await;
}

#[tokio::test]
async fn process_exec_recordings_script_batch_and_egress_policy() {
    let (server, _dir, base_url) =
        spawn_test_server(EngineKind::Chrome, RenderMode::Headless, None).await;
    let client = reqwest::Client::new();

    let exec_out: Value = client
        .post(format!("{base_url}/v1/process/exec"))
        .json(&json!({ "cmd": "echo", "args": ["hello"] }))
        .send()
        .await
        .expect("process exec")
        .json()
        .await
        .expect("json");
    assert_eq!(exec_out["exit_code"], 0);
    assert_eq!(exec_out["stdout"], "hello\n");
    assert_eq!(exec_out["timed_out"], false);

    let r1 = client
        .post(format!("{base_url}/v1/recordings/start"))
        .json(&json!({ "id": "rec-a", "fps": 24 }))
        .send()
        .await
        .expect("start rec-a");
    assert_eq!(r1.status(), 200);

    let r2 = client
        .post(format!("{base_url}/v1/recordings/start"))
        .json(&json!({ "id": "rec-b", "fps": 30 }))
        .send()
        .await
        .expect("start rec-b");
    assert_eq!(r2.status(), 200);

    let list: Value = client
        .get(format!("{base_url}/v1/recordings"))
        .send()
        .await
        .expect("list rec")
        .json()
        .await
        .expect("json");
    assert_eq!(list["recordings"].as_array().expect("arr").len(), 2);

    let stop1: Value = client
        .post(format!("{base_url}/v1/recordings/rec-a/stop"))
        .send()
        .await
        .expect("stop rec-a")
        .json()
        .await
        .expect("json");
    assert_eq!(stop1["state"], "stopped");
    assert_eq!(stop1["bytes_written"], 4096);

    let script_res: Value = client
        .post(format!("{base_url}/v1/script"))
        .json(&json!({
            "source": r#"
                local page = hb.open("https://example.com")
                local current = hb.get("url")
                return { opened = page.url, current = current.url }
            "#
        }))
        .send()
        .await
        .expect("script")
        .json()
        .await
        .expect("json");
    assert_eq!(script_res["ok"], true);
    assert_eq!(script_res["tool_calls_used"], 2);
    let val: Value = serde_json::from_str(script_res["value_json"].as_str().expect("value_json"))
        .expect("parse value_json");
    assert_eq!(val["opened"], "https://example.com");
    assert_eq!(val["current"], "https://example.com");

    let batch_res: Value = client
        .post(format!("{base_url}/v1/batch"))
        .json(&json!({
            "steps": [
                { "command": "open", "args": { "url": "https://vanta.dev" }, "save_as": "nav" },
                { "command": "snapshot", "args": {} }
            ]
        }))
        .send()
        .await
        .expect("batch")
        .json()
        .await
        .expect("json");
    assert_eq!(batch_res["ok"], true);
    assert_eq!(batch_res["tool_calls_used"], 2);
    assert_eq!(batch_res["results"][0]["url"], "https://vanta.dev");

    let initial_egress: Value = client
        .get(format!("{base_url}/v1/network/egress-policy"))
        .send()
        .await
        .expect("get egress")
        .json()
        .await
        .expect("json");
    assert_eq!(initial_egress["filtered"], false);

    let updated_egress: Value = client
        .put(format!("{base_url}/v1/network/egress-policy"))
        .json(&json!({ "filtered": true }))
        .send()
        .await
        .expect("put egress")
        .json()
        .await
        .expect("json");
    assert_eq!(updated_egress["filtered"], true);

    server.shutdown().await;
}

#[tokio::test]
async fn mesh_handler_serves_exec_command_heartbeat_and_profile_delta_over_quic() {
    let dir = TempDir::new().expect("tempdir");
    let config = NodeConfig {
        node_name: "mesh-node-1".to_string(),
        zone: "eu-central".to_string(),
        jail_root: dir.path().to_path_buf(),
        ..NodeConfig::default()
    };
    let runtime = NodeRuntime::new_for_testing(config).expect("runtime");

    let node_id = NodeIdentity::self_signed(&["localhost", "127.0.0.1"]).expect("node cert");
    let ctl_id = NodeIdentity::self_signed(&["localhost", "127.0.0.1"]).expect("ctl cert");
    let node_cert = node_id.cert_der();
    let ctl_cert = ctl_id.cert_der();

    let server_cfg = MeshServerConfig::new(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        node_id,
        ClientAuth::Required(PeerTrust::Pinned(vec![ctl_cert])),
    );
    let mesh_server = MeshServer::bind(server_cfg, runtime).expect("bind mesh server");
    let addr = mesh_server.local_addr();

    let client_cfg = MeshClientConfig::new(addr, "localhost", PeerTrust::Pinned(vec![node_cert]))
        .with_identity(ctl_id);
    let client = MeshClient::connect(client_cfg).await.expect("connect mesh");

    let resp = client
        .request(MeshRequest::ExecCommand(CommandRequest {
            session_id: Some("sess-quic".to_string()),
            command: "open".to_string(),
            args_json: r#"{"url":"https://quic.example"}"#.to_string(),
            timeout_ms: 5_000,
        }))
        .await
        .expect("exec command");
    match resp {
        MeshResponse::ExecCommand(cmd_resp) => {
            assert!(cmd_resp.ok);
            let data: Value = serde_json::from_str(&cmd_resp.data_json).expect("data json");
            assert_eq!(data["url"], "https://quic.example");
        }
        other => panic!("unexpected mesh response: {other:?}"),
    }

    let hb_resp = client
        .request(MeshRequest::Heartbeat(NodeHeartbeat {
            node_id: "mesh-node-1".to_string(),
            seq: 42,
            sent_at_ms: 1_700_000_000_000,
            health: NodeHealth::Healthy,
            free_ram_mb: 4096,
            active_sessions: 1,
            warm_chrome_slots: 2,
        }))
        .await
        .expect("heartbeat");
    match hb_resp {
        MeshResponse::Heartbeat(ack) => assert_eq!(ack.seq, 42),
        other => panic!("unexpected heartbeat response: {other:?}"),
    }

    let key = VaultKey::from_bytes([0x33u8; 32]);
    let chunk = ProfileDeltaChunk::seal(
        &key,
        ProfileDeltaMeta {
            profile_id: "prof-1".to_string(),
            base_version: 0,
            version: 1,
            fencing_token: 7,
            chunk_index: 0,
            chunk_count: 1,
        },
        b"encrypted-profile-tar-zstd",
    )
    .expect("seal chunk");

    let push_resp = client
        .request(MeshRequest::PushProfileDelta(chunk.clone()))
        .await
        .expect("push delta");
    assert!(matches!(push_resp, MeshResponse::PushProfileDelta(_)));

    let pull_resp = client
        .request(MeshRequest::PullProfileDelta(ProfileDeltaPull {
            profile_id: "prof-1".to_string(),
            since_version: 0,
            chunk_index: 0,
        }))
        .await
        .expect("pull delta");
    match pull_resp {
        MeshResponse::PullProfileDelta(pulled) => {
            let plain = pulled.open(&key).expect("decrypt");
            assert_eq!(plain, b"encrypted-profile-tar-zstd");
        }
        other => panic!("unexpected pull response: {other:?}"),
    }

    client.close().await;
    mesh_server.shutdown().await.expect("shutdown mesh");
}

#[test]
fn cli_accepts_standalone_and_systemd_bootstrap_flags() {
    let parsed = Cli::try_parse_from([
        "vanta-node",
        "serve",
        "--pid1",
        "--engine",
        "blood-browser",
        "--headful",
        "--bind",
        "127.0.0.1:10099",
        "--cdp-port",
        "9333",
        "--jail-root",
        "/tmp/custom-jail",
        "--display",
        ":99",
        "--screen-size",
        "2560x1440",
        "--webrtc-udp-ports",
        "40000-40049",
        "--jwt-secret",
        "0123456789abcdef0123456789abcdef",
        "--name",
        "vps-eu-1",
        "--zone",
        "eu-central",
        "--listen-port",
        "4433",
        "--ctl",
        "ctl.example.com:4433",
        "--tls-cert",
        "/etc/vanta/tls/node.crt",
        "--tls-key",
        "/etc/vanta/tls/node.key",
        "--ctl-pin",
        "/etc/vanta/tls/ctl.crt",
    ])
    .expect("parse all flags");

    let Commands::Serve(args) = parsed.command;
    let cfg = args.into_node_config();
    assert!(cfg.pid1);
    assert_eq!(cfg.engine, EngineKind::BloodBrowser);
    assert_eq!(cfg.render_mode, RenderMode::Headful);
    assert_eq!(cfg.bind_addr.port(), 10099);
    assert_eq!(cfg.cdp_port, 9333);
    assert_eq!(cfg.screen_size.to_string(), "2560x1440");
    assert_eq!(cfg.webrtc_udp_ports.map(|ports| ports.last), Some(40_049));
    assert_eq!(cfg.display.as_deref(), Some(":99"));
    assert_eq!(cfg.node_name, "vps-eu-1");
    assert_eq!(cfg.zone, "eu-central");
    assert_eq!(cfg.listen_port, Some(4433));
    assert_eq!(cfg.ctl_endpoint.as_deref(), Some("ctl.example.com:4433"));
}
