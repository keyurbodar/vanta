mod common;

use common::{Driver, eventually, handshake};
use serde_json::json;
use std::net::{Ipv4Addr, SocketAddr};
use tempfile::TempDir;
use vanta_mesh::{
    ClientAuth, MeshCa, MeshClient, MeshClientConfig, MeshRequest, MeshResponse, MeshServer,
    MeshServerConfig, NodeIdentity, PeerTrust, ProfileDeltaChunk, ProfileDeltaMeta,
    ProfileDeltaPull,
};
use vanta_node::{NodeConfig, NodeRuntime, NodeServer};
use vanta_policy::ViewerAccess;
use vanta_proto::{ControlMode, ErrorCode, RenderMode, SessionConfig};
use vanta_vault::VaultKey;

const LOCAL: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 0);

fn config(jail: &TempDir) -> NodeConfig {
    NodeConfig {
        bind_addr: LOCAL,
        jail_root: jail.path().to_path_buf(),
        ..NodeConfig::default()
    }
}

fn profile_requests() -> [MeshRequest; 2] {
    let meta = ProfileDeltaMeta {
        profile_id: "p".to_owned(),
        base_version: 0,
        version: 1,
        fencing_token: 1,
        chunk_index: 0,
        chunk_count: 1,
    };
    let chunk = ProfileDeltaChunk::seal(&VaultKey::from_bytes([1; 32]), meta, b"data").unwrap();
    [
        MeshRequest::PushProfileDelta(chunk),
        MeshRequest::PullProfileDelta(ProfileDeltaPull {
            profile_id: "p".to_owned(),
            since_version: 0,
            chunk_index: 0,
        }),
    ]
}

async fn outcome(client: &MeshClient, request: MeshRequest) -> Result<MeshResponse, ErrorCode> {
    match client.request(request).await {
        Ok(MeshResponse::Error(error)) | Err(error) => Err(error.code),
        Ok(response) => Ok(response),
    }
}

#[tokio::test]
async fn only_the_control_plane_moves_profile_deltas() {
    let jail = TempDir::new().unwrap();
    let ca = MeshCa::generate("test").unwrap();
    let trust = || PeerTrust::Ca(vec![ca.cert_der()]);
    let runtime = NodeRuntime::new_for_testing(config(&jail)).unwrap();
    let identity = ca.issue_node_cert(&["node.hb.local"]).unwrap();
    let server = MeshServer::bind(
        MeshServerConfig::new(LOCAL, identity, ClientAuth::Required(trust())),
        runtime.clone(),
    )
    .unwrap();
    let connect = async |identity| {
        let config = MeshClientConfig::new(server.local_addr(), "node.hb.local", trust());
        MeshClient::connect(config.with_identity(identity))
            .await
            .unwrap()
    };

    let worker = connect(ca.issue_node_cert(&["other.hb.local"]).unwrap()).await;
    for request in profile_requests() {
        assert_eq!(
            outcome(&worker, request).await.unwrap_err(),
            ErrorCode::AuthFailed
        );
    }
    assert!(runtime.find_profile_delta("p", 0, 0).is_err());
    let control = connect(ca.issue_ctl_cert(&["ctl.hb.local"]).unwrap()).await;
    for request in profile_requests() {
        outcome(&control, request).await.unwrap();
    }
    worker.close().await;
    control.close().await;
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn anonymous_mesh_peers_get_nothing_done() {
    let jail = TempDir::new().unwrap();
    let identity = NodeIdentity::self_signed(&["localhost"]).unwrap();
    let pin = PeerTrust::Pinned(vec![identity.cert_der()]);
    let runtime = NodeRuntime::new_for_testing(config(&jail)).unwrap();
    let server = MeshServer::bind(
        MeshServerConfig::new(LOCAL, identity, ClientAuth::Anonymous),
        runtime,
    )
    .unwrap();
    let client = MeshClient::connect(MeshClientConfig::new(server.local_addr(), "localhost", pin))
        .await
        .unwrap();
    for request in profile_requests() {
        assert_eq!(
            outcome(&client, request).await.unwrap_err(),
            ErrorCode::AuthFailed
        );
    }
    client.close().await;
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn recordings_cannot_leave_the_jail() {
    let (jail, outside) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let runtime = NodeRuntime::new_for_testing(config(&jail)).unwrap();
    let server = NodeServer::bind(runtime.clone()).await.unwrap();
    let root = runtime.fs().root().to_path_buf();
    std::os::unix::fs::symlink(outside.path(), root.join("link")).unwrap();
    std::os::unix::fs::symlink(outside.path().join("x.mp4"), root.join("file.mp4")).unwrap();

    let start = async |body| {
        reqwest::Client::new()
            .post(format!(
                "http://{}/v1/recordings/start",
                server.local_addr()
            ))
            .json(&body)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    };
    let absolute = outside.path().join("x.mp4");
    for path in [
        absolute.to_str().unwrap(),
        "../x.mp4",
        "link/x.mp4",
        "file.mp4",
        "a/../../x.mp4",
    ] {
        assert_eq!(
            start(json!({ "id": "r", "output_path": path })).await,
            403,
            "{path}"
        );
    }

    assert_eq!(start(json!({ "id": "/../../x" })).await, 403);
    let node = Driver::new(&runtime, "s");
    let refused = node
        .run("record", json!({ "action": "start", "path": absolute }))
        .await;
    assert_eq!(refused.unwrap_err().code, ErrorCode::PolicyDenied);

    let inside = root.join("clips/ok.mp4");
    assert_eq!(
        start(json!({ "id": "ok", "output_path": inside })).await,
        200
    );
    assert_eq!(
        runtime.recordings().get("ok").unwrap().config.output_path,
        inside
    );
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn node_commands_are_answered_by_the_node() {
    let jail = TempDir::new().unwrap();
    let runtime = NodeRuntime::new_for_testing(config(&jail)).unwrap();
    let node = Driver::new(&runtime, "s");

    node.ok(
        "fs",
        json!({ "action": "write", "path": "d/a.txt", "content": "hi" }),
    )
    .await;
    let read = node
        .ok("fs", json!({ "action": "read", "path": "d/a.txt" }))
        .await;
    assert_eq!(read["content"], "hi");
    node.ok(
        "fs",
        json!({ "action": "zip", "path": "d", "dest": "d.zip" }),
    )
    .await;
    node.ok(
        "fs",
        json!({ "action": "unzip", "path": "d.zip", "dest": "e" }),
    )
    .await;
    assert_eq!(
        node.ok("fs", json!({ "action": "list", "path": "e" }))
            .await["entries"][0]["path"],
        "e/a.txt"
    );
    let escape = node
        .run("fs", json!({ "action": "read", "path": "../x" }))
        .await;
    assert_eq!(escape.unwrap_err().code, ErrorCode::PolicyDenied);

    let shell = node
        .ok(
            "proc",
            json!({ "action": "exec", "command": "cat d/a.txt | tr h H" }),
        )
        .await;
    assert_eq!(shell["stdout"], "Hi");
    let sleeper = node
        .ok(
            "proc",
            json!({ "action": "spawn", "command": "sleep", "args": ["30"] }),
        )
        .await;
    let id = sleeper["process_id"]
        .as_str()
        .or(sleeper["id"].as_str())
        .unwrap();
    assert_eq!(
        node.ok("proc", json!({ "action": "kill", "id": id })).await["running"],
        false
    );

    node.ok("record", json!({ "action": "start", "recorder_id": "r" }))
        .await;
    node.ok(
        "record",
        json!({ "action": "mark", "recorder_id": "r", "label": "here" }),
    )
    .await;
    assert_eq!(
        node.ok("record", json!({ "action": "stop", "recorder_id": "r" }))
            .await["state"],
        "stopped"
    );
    assert_eq!(
        node.ok("record", json!({ "action": "list" })).await["recordings"][0]["id"],
        "r"
    );

    let run = node.ok("script", json!({ "script": "return 1 + 1" })).await;
    assert_eq!(
        (&run["ok"], &run["value_json"]),
        (&json!(true), &json!("2"))
    );
    let batch = node
        .ok(
            "batch",
            json!({ "steps": [{ "command": "open", "args": { "url": "https://example.com" } }] }),
        )
        .await;
    assert_eq!(batch["ok"], true, "{batch}");
    assert_eq!(
        node.ok("session", json!({ "action": "list" })).await["sessions"][0]["id"],
        "s"
    );

    runtime.control("s").acquire_human_control().unwrap();
    node.ok("fs", json!({ "action": "list" })).await;
    for (command, args) in [
        ("scrollintoview", json!({ "target": "#x" })),
        (
            "find",
            json!({ "by": "css", "value": "#x", "action": "click" }),
        ),
        ("state", json!({ "action": "import", "state": {} })),
        ("session", json!({ "action": "close" })),
    ] {
        let refused = node.run(command, args).await;
        assert_eq!(
            refused.unwrap_err().code,
            ErrorCode::HumanTakeoverActive,
            "{command}"
        );
    }
    runtime.shutdown().await;
}

#[tokio::test]
async fn a_headful_node_captures_while_someone_watches() {
    let jail = TempDir::new().unwrap();
    let runtime = NodeRuntime::new_for_testing(NodeConfig {
        render_mode: RenderMode::Headful,
        ..config(&jail)
    })
    .unwrap();

    let missing = runtime.display_view("s").err().unwrap();
    assert_eq!(missing.code, ErrorCode::NotReady);
    let browsers = runtime.browsers();
    browsers
        .create_session("s".to_owned(), headful(), 0)
        .await
        .unwrap();
    let view = runtime.display_view("s").unwrap();
    let stats = || view.hub().stats();
    assert_eq!(stats().frames_captured + stats().frames_skipped_clean, 0);
    let viewer = view
        .hub()
        .attach_viewer(ViewerAccess::from_link(true), None)
        .unwrap();
    eventually("capture ticks", || {
        stats().frames_captured + stats().frames_skipped_clean >= 3
    })
    .await;
    drop(viewer);
    assert!(!stats().capture_active);

    let refused = browsers
        .create_session("t".to_owned(), headful(), 0)
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::LeaseConflict);
    assert_eq!(
        runtime.display_view("t").err().unwrap().code,
        ErrorCode::LeaseConflict
    );
    let server = NodeServer::bind(runtime.clone()).await.unwrap();
    for (session, status) in [("t", 409), ("s", 101)] {
        let url = format!("ws://{}/s/{session}/rtc", server.local_addr());
        assert_eq!(handshake(&url, None).await, status, "{session}");
    }

    browsers
        .create_session("u".to_owned(), SessionConfig::default(), 0)
        .await
        .unwrap();
    let ended = view.subscribe_ended();
    runtime.close_session("s", 0).await.unwrap();
    assert!(*ended.borrow());
    browsers
        .create_session("t".to_owned(), headful(), 0)
        .await
        .unwrap();
    assert!(runtime.display_view("t").is_ok());
    server.shutdown().await;
    runtime.shutdown().await;
}

fn headful() -> SessionConfig {
    SessionConfig {
        render_mode: RenderMode::Headful,
        ..SessionConfig::default()
    }
}

#[tokio::test]
async fn a_takeover_stops_the_agent_in_that_session_only() {
    let jail = TempDir::new().unwrap();
    let runtime = NodeRuntime::new_for_testing(config(&jail)).unwrap();
    let (a, b) = (Driver::new(&runtime, "a"), Driver::new(&runtime, "b"));
    let open = json!({ "url": "https://example.com" });
    a.ok("open", open.clone()).await;
    b.ok("open", open.clone()).await;
    let server = NodeServer::bind(runtime.clone()).await.unwrap();
    let post = async |path: &str| {
        let url = format!("http://{}/v1/control/{path}", server.local_addr());
        let answer = reqwest::Client::new().post(url).send().await.unwrap();
        answer.status().as_u16()
    };

    assert_eq!(post("takeover").await, 400);
    assert_eq!(post("takeover?session_id=a").await, 200);
    let refused = a.run("open", open.clone()).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::HumanTakeoverActive);
    b.ok("open", open.clone()).await;
    b.ok("keyboard", json!({ "action": "type", "text": "x" }))
        .await;
    assert_eq!(runtime.control("b").mode(), ControlMode::AgentActive);
    assert_eq!(post("release?session_id=a").await, 200);
    a.ok("open", open.clone()).await;

    assert_eq!(post("lock-readonly?session_id=a").await, 200);
    assert_eq!(post("takeover?session_id=a").await, 403);
    assert_eq!(post("takeover?session_id=b").await, 200);
    assert_eq!(post("release?session_id=b").await, 200);
    assert_eq!(post("lock-readonly").await, 200);
    for session in ["a", "b", "later"] {
        let mode = runtime.control(session).mode();
        assert_eq!(mode, ControlMode::ReadOnlyLocked, "{session}");
    }
    server.shutdown().await;
    runtime.shutdown().await;
}

#[tokio::test]
async fn profile_versions_only_move_forward() {
    let jail = TempDir::new().unwrap();
    let runtime = NodeRuntime::new_for_testing(config(&jail)).unwrap();
    let push = |version, fencing_token, data: &[u8]| {
        let meta = ProfileDeltaMeta {
            profile_id: "p".to_owned(),
            base_version: version - 1,
            version,
            fencing_token,
            chunk_index: 0,
            chunk_count: 1,
        };
        let key = VaultKey::from_bytes([1; 32]);
        runtime.store_profile_delta(ProfileDeltaChunk::seal(&key, meta, data).unwrap())
    };
    push(5, 2, b"five").unwrap();

    for (version, token) in [(4, 2), (5, 2), (6, 1)] {
        let refused = push(version, token, b"stale").unwrap_err();
        assert_eq!(refused.code, ErrorCode::LeaseConflict, "{version} {token}");
    }
    assert_eq!(
        runtime.find_profile_delta("p", 0, 0).unwrap().meta.version,
        5
    );
    push(6, 2, b"six").unwrap();
    assert_eq!(
        runtime.find_profile_delta("p", 5, 0).unwrap().meta.version,
        6
    );
}
