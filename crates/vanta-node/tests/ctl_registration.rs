use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;
use tempfile::TempDir;
use tokio::sync::mpsc;
use vanta_mesh::{
    ClientAuth, HeartbeatAck, MeshCa, MeshHandler, MeshPeer, MeshRequest, MeshResponse, MeshServer,
    MeshServerConfig, NodeRegistered, PeerTrust,
};
use vanta_node::ctl_link::{start_mesh_server, start_registration};
use vanta_node::{NodeConfig, NodeRuntime};
use vanta_proto::{ErrorCode, VantaError};

struct Ctl(mpsc::UnboundedSender<MeshRequest>);

impl MeshHandler for Ctl {
    async fn handle_request(
        &self,
        _peer: &MeshPeer,
        request: MeshRequest,
    ) -> Result<MeshResponse, VantaError> {
        let answer = match &request {
            MeshRequest::RegisterNode(node) => MeshResponse::RegisterNode(NodeRegistered {
                node_id: node.id.clone(),
                heartbeat_interval_ms: 100,
            }),
            MeshRequest::Heartbeat(beat) => MeshResponse::Heartbeat(HeartbeatAck { seq: beat.seq }),
            _ => return Err(VantaError::new(ErrorCode::InvalidArgument, "unexpected")),
        };
        let _ = self.0.send(request);
        Ok(answer)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_registers_once_its_control_plane_is_up_and_again_after_a_restart() {
    let dir = TempDir::new().unwrap();
    let write = |name: &str, content: &str| -> PathBuf {
        let path = dir.path().join(name);
        std::fs::write(&path, content).unwrap();
        path
    };
    let ca = MeshCa::generate("test").unwrap();
    let identity = ca.issue_node_cert(&["n1"]).unwrap();

    let reserved = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let ctl_addr = reserved.local_addr().unwrap();
    drop(reserved);
    let config = NodeConfig {
        node_name: "n1".to_owned(),
        jail_root: dir.path().join("jail"),
        listen_port: Some(0),
        ctl_endpoint: Some(format!("https://localhost:{}", ctl_addr.port())),
        tls_cert: Some(write("node.crt", identity.cert_pem())),
        tls_key: Some(write("node.key", identity.key_pem())),
        ctl_ca: Some(write("ctl.crt", ca.cert_pem())),
        ..NodeConfig::default()
    };
    let http: SocketAddr = "127.0.0.1:4321".parse().unwrap();

    let bare = NodeRuntime::new_for_testing(NodeConfig {
        tls_cert: None,
        tls_key: None,
        ..config.clone()
    })
    .unwrap();
    assert!(start_mesh_server(&bare).unwrap().is_none());
    assert!(start_registration(&bare, None, http).unwrap().is_none());

    let runtime = NodeRuntime::new_for_testing(config).unwrap();
    let mesh = start_mesh_server(&runtime).unwrap().unwrap();
    let mesh_port = mesh.local_addr().port();
    let registration = start_registration(&runtime, Some(mesh.local_addr()), http)
        .unwrap()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!registration.is_finished());

    for start in 0..2 {
        let (seen, mut requests) = mpsc::unbounded_channel();
        let server = {
            let mut attempt = 0;
            loop {
                match MeshServer::bind(
                    MeshServerConfig::new(
                        ctl_addr,
                        ca.issue_ctl_cert(&["localhost"]).unwrap(),
                        ClientAuth::Required(PeerTrust::Ca(vec![ca.cert_der()])),
                    ),
                    Ctl(seen.clone()),
                ) {
                    Ok(server) => break server,
                    Err(err) if attempt < 40 => {
                        attempt += 1;
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        let _ = err;
                    }
                    Err(err) => panic!("failed to bind mesh server on start {start}: {err:?}"),
                }
            }
        };
        let mut next = async || {
            tokio::time::timeout(Duration::from_secs(25), requests.recv())
                .await
                .expect("the node calls")
                .unwrap()
        };
        let MeshRequest::RegisterNode(node) = next().await else {
            panic!("heartbeat before registration, start {start}");
        };
        assert_eq!(node.id, "n1");
        assert_eq!(node.endpoint, format!("0.0.0.0:{mesh_port}"));
        assert_eq!(node.tags, ["http-endpoint=127.0.0.1:4321"]);
        assert!(node.total_ram_mb > 0);
        let mut last = 0;
        for _ in 0..2 {
            let MeshRequest::Heartbeat(beat) = next().await else {
                panic!("registered twice");
            };
            assert!(beat.seq > last && beat.node_id == "n1");
            last = beat.seq;
        }
        server.shutdown().await.unwrap();
    }
    registration.abort();
    mesh.shutdown().await.unwrap();
    runtime.shutdown().await;
}
