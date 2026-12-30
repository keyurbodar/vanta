use bytes::Bytes;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::timeout;
use vanta_mesh::*;
use vanta_proto::*;
use vanta_vault::VaultKey;

const TICK: Duration = Duration::from_secs(10);

#[derive(Default)]
struct State {
    chunk: Mutex<Option<ProfileDeltaChunk>>,
    slow_started: Notify,
}

#[derive(Clone, Default)]
struct TestNode(Arc<State>);

impl MeshHandler for TestNode {
    async fn handle_request(
        &self,
        peer: &MeshPeer,
        request: MeshRequest,
    ) -> Result<MeshResponse, VantaError> {
        Ok(match request {
            MeshRequest::ExecCommand(c) => match c.command.as_str() {
                "slow" => {
                    self.0.slow_started.notify_one();
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    MeshResponse::ExecCommand(CommandResponse::ok("\"slow\"", 300))
                }
                "hang" => std::future::pending().await,
                "whoami" => MeshResponse::ExecCommand(CommandResponse::ok(
                    peer.certificate().is_some().to_string(),
                    0,
                )),
                "huge" => MeshResponse::ExecCommand(CommandResponse::ok(
                    "x".repeat(MAX_MESH_FRAME_BYTES),
                    0,
                )),
                _ => MeshResponse::ExecCommand(CommandResponse::ok(c.args_json, 1)),
            },
            MeshRequest::RegisterNode(n) => MeshResponse::RegisterNode(NodeRegistered {
                node_id: n.id,
                heartbeat_interval_ms: 1000,
            }),
            MeshRequest::Heartbeat(h) => MeshResponse::Heartbeat(HeartbeatAck { seq: h.seq }),
            MeshRequest::PushProfileDelta(chunk) => {
                let ack = ProfileDeltaAck {
                    profile_id: chunk.meta.profile_id.clone(),
                    version: chunk.meta.version,
                    chunk_index: chunk.meta.chunk_index,
                };
                *self.0.chunk.lock().unwrap() = Some(chunk);
                MeshResponse::PushProfileDelta(ack)
            }
            MeshRequest::CreateSession(_) | MeshRequest::CloseSession(_) => {
                panic!("session requests have their own handler methods")
            }
            MeshRequest::PullProfileDelta(_) => {
                let chunk = self.0.chunk.lock().unwrap().clone();
                MeshResponse::PullProfileDelta(
                    chunk.ok_or_else(|| VantaError::new(ErrorCode::NotFound, "no delta"))?,
                )
            }
        })
    }

    fn handle_datagram(&self, peer: &MeshPeer, datagram: MeshDatagram) {
        peer.send_datagram(datagram).unwrap();
    }
}

fn exec(command: &str, args: &str, timeout_ms: u64) -> CommandRequest {
    CommandRequest {
        session_id: None,
        command: command.into(),
        args_json: args.into(),
        timeout_ms,
    }
}

fn heartbeat(seq: u64) -> NodeHeartbeat {
    NodeHeartbeat {
        node_id: "n1".into(),
        seq,
        sent_at_ms: 0,
        health: NodeHealth::Healthy,
        free_ram_mb: 1,
        active_sessions: 0,
        warm_chrome_slots: 0,
    }
}

fn start(identity: NodeIdentity, auth: ClientAuth) -> (MeshServer, TestNode) {
    let node = TestNode::default();
    let config = MeshServerConfig::new("127.0.0.1:0".parse().unwrap(), identity, auth);
    (MeshServer::bind(config, node.clone()).unwrap(), node)
}

fn dial(server: &MeshServer, trust: PeerTrust) -> MeshClientConfig {
    MeshClientConfig::new(server.local_addr(), "localhost", trust)
}

async fn pinned_pair() -> (MeshServer, TestNode, MeshClient) {
    let identity = NodeIdentity::self_signed(&["localhost"]).unwrap();
    let pin = PeerTrust::Pinned(vec![identity.cert_der()]);
    let (server, node) = start(identity, ClientAuth::Anonymous);
    let client = MeshClient::connect(dial(&server, pin)).await.unwrap();
    (server, node, client)
}

#[tokio::test]
async fn pinned_client_completes_rpcs_and_datagrams() {
    let (server, _node, client) = pinned_pair().await;

    let args = r#"{"url":"https://example.com"}"#;
    let reply = client.exec_command(exec("goto", args, 1000)).await.unwrap();
    assert_eq!(reply, CommandResponse::ok(args, 1));
    assert_eq!(client.heartbeat(heartbeat(42)).await.unwrap().seq, 42);

    let sent = MeshDatagram::Heartbeat(heartbeat(43));
    let mut echoed = None;
    for _ in 0..20 {
        client.send_datagram(sent.clone()).unwrap();
        if let Ok(got) = timeout(Duration::from_millis(500), client.read_datagram()).await {
            echoed = Some(got.unwrap());
            break;
        }
    }
    assert_eq!(echoed, Some(sent));

    let too_big = MeshDatagram::Screencast(ScreencastFragment {
        session_id: "s".into(),
        seq: 0,
        timestamp_ms: 0,
        keyframe: false,
        index: 0,
        count: 1,
        data: vec![0; 60_000].into(),
    });
    assert_eq!(
        client.send_datagram(too_big).unwrap_err().code,
        ErrorCode::LimitExceeded
    );
    client.close().await;
    timeout(TICK, server.shutdown()).await.unwrap().unwrap();
}

#[tokio::test]
async fn screencast_frame_crosses_as_datagram_fragments() {
    let (_server, _node, client) = pinned_pair().await;
    let mut rx = ScreencastReassembler::new("s");
    let mut frame = ScreencastFrame {
        session_id: "s".into(),
        seq: 0,
        timestamp_ms: 9,
        keyframe: true,
        data: (0..8000).map(|i| i as u8).collect::<Bytes>(),
    };
    for seq in 1..=20 {
        frame.seq = seq;
        let max = client.max_datagram_size().unwrap();
        for part in frame.fragment(max).unwrap() {
            client.send_datagram(part).unwrap();
        }
        while let Ok(got) = timeout(Duration::from_millis(500), client.read_datagram()).await {
            let MeshDatagram::Screencast(part) = got.unwrap() else {
                panic!("wrong datagram kind");
            };
            if let Some(done) = rx.push(part) {
                assert_eq!(done, frame);
                return;
            }
        }
    }
    panic!("no frame completed");
}

#[tokio::test]
async fn encrypted_profile_delta_push_then_pull() {
    let (_server, _node, client) = pinned_pair().await;
    let pull = ProfileDeltaPull {
        profile_id: "work".into(),
        since_version: 1,
        chunk_index: 0,
    };

    let missing = client.pull_profile_delta(pull.clone()).await.unwrap_err();
    assert_eq!(missing, VantaError::new(ErrorCode::NotFound, "no delta"));

    let key = VaultKey::generate().unwrap();
    let plaintext: Vec<u8> = (0..3_000_000u32).map(|i| i as u8).collect();
    let meta = ProfileDeltaMeta {
        profile_id: "work".into(),
        base_version: 1,
        version: 2,
        fencing_token: 1,
        chunk_index: 0,
        chunk_count: 1,
    };
    let chunk = ProfileDeltaChunk::seal(&key, meta, &plaintext).unwrap();
    assert_eq!(client.push_profile_delta(chunk).await.unwrap().version, 2);
    let pulled = client.pull_profile_delta(pull).await.unwrap();
    assert_eq!(pulled.open(&key).unwrap(), plaintext);
}

#[tokio::test]
async fn untrusted_or_misnamed_server_is_rejected_in_the_handshake() {
    let identity = NodeIdentity::self_signed(&["localhost"]).unwrap();
    let good = PeerTrust::Pinned(vec![identity.cert_der()]);
    let (server, _node) = start(identity, ClientAuth::Anonymous);
    let other = NodeIdentity::self_signed(&["localhost"])
        .unwrap()
        .cert_der();
    let other_ca = MeshCa::generate("other").unwrap().cert_der();

    let mut wrong_name = dial(&server, good);
    wrong_name.server_name = "evil.example".into();
    for config in [
        dial(&server, PeerTrust::Pinned(vec![other])),
        dial(&server, PeerTrust::Ca(vec![other_ca])),
        wrong_name,
    ] {
        let error = MeshClient::connect(config).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::AuthFailed, "{error:?}");
    }
    let empty = MeshClient::connect(dial(&server, PeerTrust::Pinned(vec![]))).await;
    assert_eq!(empty.unwrap_err().code, ErrorCode::InvalidArgument);
}

#[tokio::test]
async fn mutual_tls_accepts_only_trusted_clients() {
    let ca = MeshCa::generate("mesh").unwrap();

    let ca = MeshCa::from_pem(ca.cert_pem(), &ca.key_pem()).unwrap();
    let ca_trust = PeerTrust::Ca(vec![ca.cert_der()]);
    let ctl = ca.issue_ctl_cert(&["ctl"]).unwrap();
    let pins = PeerTrust::Pinned(vec![ctl.cert_der()]);

    for auth in [ca_trust.clone(), pins] {
        let server_id = ca.issue(&["localhost"]).unwrap();
        let (server, _node) = start(server_id, ClientAuth::Required(auth));
        let ctl = NodeIdentity::from_pem(ctl.cert_pem(), ctl.key_pem()).unwrap();
        let config = dial(&server, ca_trust.clone()).with_identity(ctl);
        let client = MeshClient::connect(config).await.unwrap();
        let reply = client.exec_command(exec("whoami", "", 0)).await.unwrap();
        assert_eq!(reply.data_json, "true");

        let stranger = NodeIdentity::self_signed(&["ctl"]).unwrap();
        for config in [
            dial(&server, ca_trust.clone()),
            dial(&server, ca_trust.clone()).with_identity(stranger),
        ] {
            let result = match MeshClient::connect(config).await {
                Ok(client) => client.exec_command(exec("whoami", "", 0)).await,
                Err(error) => Err(error),
            };
            let error = result.unwrap_err();
            assert_eq!(error.code, ErrorCode::AuthFailed, "{error:?}");
        }
    }
}

#[tokio::test]
async fn shutdown_delivers_in_flight_responses_then_refuses_work() {
    let (server, node, client) = pinned_pair().await;
    let worker = client.clone();
    let slow = tokio::spawn(async move { worker.exec_command(exec("slow", "", 5000)).await });
    timeout(TICK, node.0.slow_started.notified()).await.unwrap();
    timeout(TICK, server.shutdown()).await.unwrap().unwrap();
    assert_eq!(slow.await.unwrap().unwrap().data_json, "\"slow\"");
    let error = client.exec_command(exec("goto", "", 0)).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::TransportFailed);
}

#[tokio::test]
async fn shutdown_is_bounded_when_a_handler_hangs() {
    let identity = NodeIdentity::self_signed(&["localhost"]).unwrap();
    let pin = PeerTrust::Pinned(vec![identity.cert_der()]);
    let mut config = MeshServerConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        identity,
        ClientAuth::Anonymous,
    );
    config.drain_timeout = Duration::from_millis(200);
    let server = MeshServer::bind(config, TestNode::default()).unwrap();
    let client = MeshClient::connect(dial(&server, pin)).await.unwrap();
    let hung = tokio::spawn(async move { client.exec_command(exec("hang", "", 0)).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    timeout(TICK, server.shutdown()).await.unwrap().unwrap();
    assert!(hung.await.unwrap().is_err());
}

#[tokio::test]
async fn oversized_response_becomes_a_typed_error() {
    let (_server, _node, client) = pinned_pair().await;
    let error = client.exec_command(exec("huge", "", 0)).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::LimitExceeded);
}

#[tokio::test]
async fn hung_rpc_times_out_without_breaking_the_connection() {
    let identity = NodeIdentity::self_signed(&["localhost"]).unwrap();
    let pin = PeerTrust::Pinned(vec![identity.cert_der()]);
    let (server, _node) = start(identity, ClientAuth::Anonymous);
    let mut config = dial(&server, pin);
    config.rpc_timeout = Duration::from_millis(200);
    let client = MeshClient::connect(config).await.unwrap();
    let error = client.exec_command(exec("hang", "", 0)).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Timeout);
    client.exec_command(exec("goto", "1", 0)).await.unwrap();
}

#[derive(Clone, Default)]
struct SessionNode(Arc<Mutex<Vec<MeshRequest>>>);

impl MeshHandler for SessionNode {
    async fn handle_request(
        &self,
        _peer: &MeshPeer,
        _request: MeshRequest,
    ) -> Result<MeshResponse, VantaError> {
        Err(VantaError::new(ErrorCode::InvalidArgument, "unexpected"))
    }

    async fn create_session(
        &self,
        _peer: &MeshPeer,
        request: CreateSessionMeshRequest,
    ) -> Result<MeshResponse, VantaError> {
        let session_id = request.session_id.clone();
        let mut log = self.0.lock().unwrap();
        log.push(MeshRequest::CreateSession(request));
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
        self.0
            .lock()
            .unwrap()
            .push(MeshRequest::CloseSession(request));
        Ok(MeshResponse::SessionClosed { session_id })
    }
}

fn create_request() -> CreateSessionMeshRequest {
    CreateSessionMeshRequest {
        session_id: "s_1".into(),
        config: SessionConfig {
            profile: Some("work".into()),
            ..SessionConfig::default()
        },
        fencing_token: 7,
    }
}

fn close_request() -> CloseSessionMeshRequest {
    CloseSessionMeshRequest {
        session_id: "s_1".into(),
        fencing_token: 7,
    }
}

#[tokio::test]
async fn session_lifecycle_reaches_overridden_handlers() {
    let identity = NodeIdentity::self_signed(&["localhost"]).unwrap();
    let pin = PeerTrust::Pinned(vec![identity.cert_der()]);
    let node = SessionNode::default();
    let bind = "127.0.0.1:0".parse().unwrap();
    let config = MeshServerConfig::new(bind, identity, ClientAuth::Anonymous);
    let server = MeshServer::bind(config, node.clone()).unwrap();
    let client = MeshClient::connect(dial(&server, pin)).await.unwrap();

    assert!(client.create_session(create_request()).await.unwrap());
    client.close_session(close_request()).await.unwrap();
    assert_eq!(
        *node.0.lock().unwrap(),
        [
            MeshRequest::CreateSession(create_request()),
            MeshRequest::CloseSession(close_request()),
        ]
    );
}

#[tokio::test]
async fn handlers_without_session_support_say_so() {
    let (server, _node, client) = pinned_pair().await;

    assert!(!client.create_session(create_request()).await.unwrap());
    let error = client.close_session(close_request()).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::UnsupportedByEngine);

    assert!(!client.is_closed());
    timeout(TICK, server.shutdown()).await.unwrap().unwrap();
    assert!(client.heartbeat(heartbeat(1)).await.is_err());
    assert!(client.is_closed());
}

#[test]
fn certificates_carry_exactly_the_role_they_were_issued_for() {
    let ca = MeshCa::generate("mesh").unwrap();
    let role = |id: &NodeIdentity| MeshRole::of_certificate(&id.cert_der());
    let ctl = ca.issue_ctl_cert(&["vanta-ctl", "localhost"]).unwrap();
    let node = ca.issue_node_cert(&["vps-1"]).unwrap();
    assert_eq!(role(&ctl), Some(MeshRole::ControlPlane));
    assert_eq!(role(&node), Some(MeshRole::WorkerNode));
    assert_eq!(role(&ca.issue(&["vps-1"]).unwrap()), None);

    for name in [
        "vanta-ctl",
        "localhost",
        "local",
        "VANTA-CTL",
        "Local",
        "vanta-ctl.",
    ] {
        assert!(is_reserved_node_name(name), "{name}");
        let error = ca.issue_node_cert(&["vps-1", name]).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidArgument, "{name}");
    }

    for name in [
        "role-ctl.hb.internal",
        "ROLE-CTL.HB.internal.",
        "*.hb.internal",
    ] {
        assert!(is_reserved_node_name(name), "{name}");
        assert!(ca.issue_node_cert(&[name]).is_err(), "{name}");
        assert!(ca.issue(&[name]).is_err(), "{name}");
        assert!(NodeIdentity::self_signed(&[name]).is_err(), "{name}");
    }
}

#[tokio::test]
async fn a_worker_cannot_command_another_worker() {
    let ca = MeshCa::generate("mesh").unwrap();
    let trust = PeerTrust::Ca(vec![ca.cert_der()]);
    let (server, _node) = start(
        ca.issue_node_cert(&["vps-1"]).unwrap(),
        ClientAuth::Required(trust.clone()),
    );
    let connect = |identity| {
        let config = MeshClientConfig::new(server.local_addr(), "vps-1", trust.clone());
        MeshClient::connect(config.with_identity(identity))
    };

    for identity in [
        ca.issue_node_cert(&["vps-2"]).unwrap(),
        ca.issue(&["vanta-ctl"]).unwrap(),
    ] {
        let worker = connect(identity).await.unwrap();

        assert_eq!(worker.heartbeat(heartbeat(1)).await.unwrap().seq, 1);
        let refused = [
            worker
                .exec_command(exec("whoami", "", 0))
                .await
                .map(|_| ())
                .unwrap_err(),
            worker
                .create_session(create_request())
                .await
                .map(|_| ())
                .unwrap_err(),
            worker.close_session(close_request()).await.unwrap_err(),
        ];
        for error in refused {
            assert_eq!(error.code, ErrorCode::AuthFailed, "{error:?}");
        }
    }

    let ctl = connect(ca.issue_ctl_cert(&["vanta-ctl"]).unwrap())
        .await
        .unwrap();
    assert!(ctl.exec_command(exec("whoami", "", 0)).await.unwrap().ok);
    assert!(!ctl.create_session(create_request()).await.unwrap());
}

#[tokio::test]
async fn live_view_tunnels_carry_bytes_both_ways_for_the_control_plane_only() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let echo = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = echo.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = echo.accept().await {
            tokio::spawn(async move {
                let (mut read, mut write) = stream.split();
                let _ = tokio::io::copy(&mut read, &mut write).await;
            });
        }
    });
    let ca = MeshCa::generate("mesh").unwrap();
    let trust = PeerTrust::Ca(vec![ca.cert_der()]);
    let config = MeshServerConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ca.issue_node_cert(&["n1"]).unwrap(),
        ClientAuth::Required(trust.clone()),
    );
    let server = MeshServer::bind(config, TestNode::default()).unwrap();
    let connect = async |identity| {
        let config = MeshClientConfig::new(server.local_addr(), "n1", trust.clone());
        MeshClient::connect(config.with_identity(identity))
            .await
            .unwrap()
    };
    let open = |http_port| MeshLiveViewOpen {
        session_id: "s".into(),
        http_port,
        http_ip: None,
    };

    let node = connect(ca.issue_node_cert(&["n2"]).unwrap()).await;
    let refused = node.open_live_view_tunnel(open(port)).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::AuthFailed);

    let ctl = connect(ca.issue_ctl_cert(&["vanta-ctl"]).unwrap()).await;
    let mut tunnel = ctl.open_live_view_tunnel(open(port)).await.unwrap();
    let sent: Vec<u8> = (0..300_000u32).map(|i| i as u8).collect();
    let mut got = vec![0; sent.len()];
    let (mut read, mut write) = tokio::io::split(&mut tunnel);
    let (wrote, read) = timeout(TICK, async {
        tokio::join!(write.write_all(&sent), read.read_exact(&mut got))
    })
    .await
    .unwrap();
    wrote.unwrap();
    read.unwrap();
    assert_eq!(got, sent);

    let answer = ctl.exec_command(exec("echo", "{}", 1000)).await.unwrap();
    assert_eq!(answer.data_json, "{}");

    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let vacant = dead.local_addr().unwrap().port();
    drop(dead);
    let failed = ctl.open_live_view_tunnel(open(vacant)).await.unwrap_err();
    assert_eq!(failed.code, ErrorCode::NotReady);

    timeout(Duration::from_secs(5), server.shutdown())
        .await
        .unwrap()
        .unwrap();
    assert!(!matches!(tunnel.read(&mut [0; 1]).await, Ok(1..)));
}
