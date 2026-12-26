use base64::Engine as _;
use serde_json::{Value, json};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use vanta_engines::EngineLocator;
use vanta_mesh::{
    ClientAuth, CloseSessionMeshRequest, CreateSessionMeshRequest, MeshCa, MeshClient,
    MeshClientConfig, MeshRequest, MeshResponse, MeshServer, MeshServerConfig, PeerTrust,
};
use vanta_node::{NodeConfig, NodeRuntime, NodeServer};
use vanta_policy::EgressConfig;
use vanta_proto::{CommandRequest, EngineKind, ErrorCode, RenderMode, SessionConfig};

const PLAYWRIGHT_CHROME_FALLBACK: &str = "/usr/bin/google-chrome-stable";

fn find_chrome_binary() -> Option<PathBuf> {
    if let Some(env_path) = std::env::var_os("VANTA_CHROME_BIN").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(env_path);
        if p.is_file() {
            return Some(p);
        }
    }
    let fallback = PathBuf::from(PLAYWRIGHT_CHROME_FALLBACK);
    if fallback.is_file() {
        return Some(fallback);
    }
    None
}

async fn start_interactive_html_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind html server");
    let addr = listener.local_addr().expect("local addr");

    let html = r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <title>Vanta Live Chrome Test</title>
  <style>
    body { font-family: sans-serif; padding: 24px; }
    button { padding: 12px 24px; font-size: 16px; }
    input { padding: 8px 12px; font-size: 16px; margin-left: 12px; }
  </style>
</head>
<body>
  <button id="inc" type="button">Count: 0</button>
  <input id="name" type="text" placeholder="Your name" value="initial" />
  <script>
    let count = 0;
    const btn = document.getElementById('inc');
    btn.addEventListener('click', () => {
      count += 1;
      btn.textContent = 'Count: ' + count;
    });
  </script>
</body>
</html>"#;

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let body = html.as_bytes();
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
                let _ = stream.write_all(header.as_bytes()).await;
                let _ = stream.write_all(body).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    addr
}

async fn exec_over_mesh(
    client: &MeshClient,
    session_id: &str,
    command: &str,
    args: Value,
) -> Value {
    let resp = client
        .request(MeshRequest::ExecCommand(CommandRequest {
            session_id: Some(session_id.to_owned()),
            command: command.to_owned(),
            args_json: args.to_string(),
            timeout_ms: 15_000,
        }))
        .await
        .expect("mesh exec_command RPC");

    match resp {
        MeshResponse::ExecCommand(cmd) => {
            assert!(
                cmd.ok,
                "command '{command}' failed: {:?} (data: {})",
                cmd.error, cmd.data_json
            );
            serde_json::from_str(&cmd.data_json).expect("valid command data_json")
        }
        other => panic!("unexpected mesh response for '{command}': {other:?}"),
    }
}

fn find_ref_in_snapshot(snapshot: &str, needle: &str) -> Option<String> {
    for line in snapshot.lines() {
        if line.contains(needle)
            && let Some(start) = line.find("[ref=@e")
        {
            let rest = &line[start + 5..];
            if let Some(end) = rest.find(']') {
                return Some(rest[..end].to_owned());
            }
        }
    }
    None
}

#[tokio::test]
async fn real_chrome_end_to_end_over_quic_mesh() {
    let Some(chrome_bin) = find_chrome_binary() else {
        eprintln!(
            "skipping real_chrome_end_to_end_over_quic_mesh: no Chrome binary found at VANTA_CHROME_BIN or {PLAYWRIGHT_CHROME_FALLBACK}"
        );
        return;
    };

    let html_addr = start_interactive_html_server().await;
    let page_url = format!("http://{html_addr}/");

    let dir = TempDir::new().expect("tempdir");
    let locator = EngineLocator::new(vec![]).with_override(EngineKind::Chrome, &chrome_bin);
    let config = NodeConfig {
        node_name: "live-chrome-node".to_owned(),
        zone: "local".to_owned(),
        engine: EngineKind::Chrome,
        render_mode: RenderMode::Headless,
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        jail_root: dir.path().to_path_buf(),
        egress_config: EgressConfig {
            allow_private_networks: true,
            ..EgressConfig::default()
        },
        engine_locator: Some(locator),
        no_sandbox: true,
        ..NodeConfig::default()
    };

    let runtime = NodeRuntime::new(config).expect("NodeRuntime::new");
    let node_server = NodeServer::bind(runtime.clone())
        .await
        .expect("bind vanta-node HTTP server");

    let ca = MeshCa::generate("hb-test-ca").expect("generate mesh CA");
    let node_identity = ca
        .issue_node_cert(&["live-chrome-node.hb.local", "127.0.0.1"])
        .expect("issue node cert");
    let ctl_identity = ca
        .issue_ctl_cert(&["localhost", "127.0.0.1"])
        .expect("issue ctl cert");
    let peer_node_identity = ca
        .issue_node_cert(&["peer-node.hb.local", "127.0.0.1"])
        .expect("issue peer node cert");
    let ca_cert = ca.cert_der();

    let mesh_cfg = MeshServerConfig::new(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        node_identity,
        ClientAuth::Required(PeerTrust::Ca(vec![ca_cert.clone()])),
    );
    let mesh_server = MeshServer::bind(mesh_cfg, runtime.clone()).expect("bind MeshServer");
    let mesh_addr = mesh_server.local_addr();

    let rogue_client = MeshClient::connect(
        MeshClientConfig::new(
            mesh_addr,
            "live-chrome-node.hb.local",
            PeerTrust::Ca(vec![ca_cert.clone()]),
        )
        .with_identity(peer_node_identity),
    )
    .await
    .expect("connect rogue peer");
    let rogue_res = rogue_client
        .request(MeshRequest::CreateSession(CreateSessionMeshRequest {
            session_id: "sess-denied".to_owned(),
            config: SessionConfig::default(),
            fencing_token: 1,
        }))
        .await;
    match rogue_res {
        Ok(MeshResponse::Error(err)) => assert_eq!(err.code, ErrorCode::AuthFailed),
        Err(err) => assert_eq!(err.code, ErrorCode::AuthFailed),
        other => panic!("expected AuthFailed for non-ControlPlane peer, got {other:?}"),
    }
    rogue_client.close().await;

    let ctl_client = MeshClient::connect(
        MeshClientConfig::new(
            mesh_addr,
            "live-chrome-node.hb.local",
            PeerTrust::Ca(vec![ca_cert]),
        )
        .with_identity(ctl_identity),
    )
    .await
    .expect("connect control-plane MeshClient");

    let session_id = "sess-real-chrome-1";

    let created = ctl_client
        .request(MeshRequest::CreateSession(CreateSessionMeshRequest {
            session_id: session_id.to_owned(),
            config: SessionConfig {
                engine: EngineKind::Chrome,
                render_mode: RenderMode::Headless,
                ..SessionConfig::default()
            },
            fencing_token: 1,
        }))
        .await
        .expect("CreateSession RPC");
    match created {
        MeshResponse::SessionCreated {
            session_id: sid,
            ready,
        } => {
            assert_eq!(sid, session_id);
            assert!(ready, "real Chrome session should be ready");
        }
        other => panic!("unexpected CreateSession response: {other:?}"),
    }
    assert_eq!(runtime.browsers().active_session_count().await, 1);

    let opened = exec_over_mesh(&ctl_client, session_id, "open", json!({ "url": page_url })).await;
    assert_eq!(opened["engine"], "chrome");
    assert_eq!(opened["title"], "Vanta Live Chrome Test");
    assert!(
        opened["url"]
            .as_str()
            .expect("url str")
            .starts_with(&page_url)
    );

    let snap1 = exec_over_mesh(
        &ctl_client,
        session_id,
        "snapshot",
        json!({ "interactive": true }),
    )
    .await;
    let snap1_text = snap1["snapshot"].as_str().expect("snapshot text");
    assert!(
        snap1_text.contains("Count: 0"),
        "expected 'Count: 0' in snapshot:\n{snap1_text}"
    );
    let btn_ref = find_ref_in_snapshot(snap1_text, "Count: 0").expect("button @eN ref");
    assert_eq!(
        btn_ref, "@e1",
        "expected Count: 0 button to be @e1, snapshot:\n{snap1_text}"
    );
    let input_ref = find_ref_in_snapshot(snap1_text, "textbox")
        .or_else(|| find_ref_in_snapshot(snap1_text, "Your name"))
        .expect("input @eN ref");
    assert!(snap1["node_count"].as_u64().unwrap_or(0) > 0);
    assert!(snap1["ref_count"].as_u64().unwrap_or(0) >= 2);

    let clicked = exec_over_mesh(
        &ctl_client,
        session_id,
        "click",
        json!({ "target": btn_ref }),
    )
    .await;
    assert_eq!(clicked["clicked"], true);

    let snap2 = exec_over_mesh(
        &ctl_client,
        session_id,
        "snapshot",
        json!({ "interactive": true, "diff": true }),
    )
    .await;
    let snap2_text = snap2["snapshot"].as_str().expect("snapshot2 text");
    assert!(
        snap2_text.contains("Count: 1"),
        "expected 'Count: 1' after click:\n{snap2_text}"
    );
    assert_eq!(snap2["diff"]["changed"], true);
    let unified = snap2["diff"]["unified_diff"]
        .as_str()
        .expect("unified_diff");
    assert!(
        unified.contains("Count: 0") && unified.contains("Count: 1"),
        "expected unified diff from Count: 0 to Count: 1, got:\n{unified}"
    );

    let filled = exec_over_mesh(
        &ctl_client,
        session_id,
        "fill",
        json!({ "target": input_ref, "value": "Vanta" }),
    )
    .await;
    assert_eq!(filled["filled"], true);

    let eval_res = exec_over_mesh(
        &ctl_client,
        session_id,
        "eval",
        json!({ "script": "document.getElementById('name').value" }),
    )
    .await;
    assert_eq!(eval_res["value"], "Vanta");

    let got_title =
        exec_over_mesh(&ctl_client, session_id, "get", json!({ "kind": "title" })).await;
    assert_eq!(got_title["title"], "Vanta Live Chrome Test");

    let shot = exec_over_mesh(
        &ctl_client,
        session_id,
        "screenshot",
        json!({ "format": "png" }),
    )
    .await;
    assert_eq!(shot["format"], "png");
    let b64 = shot["data_base64"].as_str().expect("data_base64");
    let png_bytes = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .expect("valid base64 PNG");
    assert!(png_bytes.len() > 100, "PNG should be non-empty");
    assert_eq!(
        &png_bytes[..8],
        &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A],
        "screenshot must be a valid PNG"
    );

    let closed = ctl_client
        .request(MeshRequest::CloseSession(CloseSessionMeshRequest {
            session_id: session_id.to_owned(),
            fencing_token: 1,
        }))
        .await
        .expect("CloseSession RPC");
    match closed {
        MeshResponse::SessionClosed { session_id: sid } => assert_eq!(sid, session_id),
        other => panic!("unexpected CloseSession response: {other:?}"),
    }
    assert_eq!(runtime.browsers().active_session_count().await, 0);

    ctl_client.close().await;
    mesh_server.shutdown().await.expect("shutdown mesh");
    node_server.shutdown().await;
}

#[tokio::test]
async fn default_egress_policy_blocks_cloud_metadata_ssrf_and_no_fake_success_without_binary() {
    let dir = TempDir::new().expect("tempdir");

    let config = NodeConfig {
        node_name: "strict-node".to_owned(),
        zone: "prod".to_owned(),
        jail_root: dir.path().to_path_buf(),
        engine_locator: Some(EngineLocator::new(vec![])),
        ..NodeConfig::default()
    };
    let runtime = NodeRuntime::new(config).expect("NodeRuntime::new");

    let ssrf_resp = runtime
        .execute_command(CommandRequest {
            session_id: Some("sess-ssrf".to_owned()),
            command: "open".to_owned(),
            args_json: json!({ "url": "http://169.254.169.254/latest/meta-data/" }).to_string(),
            timeout_ms: 5_000,
        })
        .await;
    assert!(!ssrf_resp.ok, "metadata SSRF URL must not succeed");
    assert_eq!(
        ssrf_resp.error.as_ref().map(|e| e.code),
        Some(ErrorCode::SsrfBlocked),
        "expected SsrfBlocked, got {:?}",
        ssrf_resp.error
    );

    let missing_bin_resp = runtime
        .execute_command(CommandRequest {
            session_id: Some("sess-no-bin".to_owned()),
            command: "open".to_owned(),
            args_json: json!({ "url": "https://example.com" }).to_string(),
            timeout_ms: 5_000,
        })
        .await;
    assert!(!missing_bin_resp.ok, "missing browser must not fake ok");
    assert_eq!(
        missing_bin_resp.error.as_ref().map(|e| e.code),
        Some(ErrorCode::NotReady),
        "expected NotReady when browser binary is missing, got {:?}",
        missing_bin_resp.error
    );

    let no_sess_resp = runtime
        .execute_command(CommandRequest {
            session_id: Some("sess-unstarted".to_owned()),
            command: "snapshot".to_owned(),
            args_json: "{}".to_owned(),
            timeout_ms: 5_000,
        })
        .await;
    assert!(!no_sess_resp.ok);
    assert_eq!(
        no_sess_resp.error.as_ref().map(|e| e.code),
        Some(ErrorCode::NotReady),
        "expected NotReady when session is not running, got {:?}",
        no_sess_resp.error
    );

    runtime.shutdown().await;
}
