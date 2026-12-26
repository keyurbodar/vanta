mod common;

use axum::Extension;
use axum::extract::ConnectInfo;
use common::handshake;
use std::net::SocketAddr;
use tempfile::TempDir;
use vanta_node::{Cli, Commands, NodeConfig, NodeRuntime, NodeServer, build_router};
use vanta_proto::ErrorCode;

const SECRET: &str = "a-live-view-secret-of-more-than-32-bytes";

fn config(jail: &TempDir) -> NodeConfig {
    NodeConfig {
        bind_addr: ([127, 0, 0, 1], 0).into(),
        jail_root: jail.path().to_path_buf(),
        ..NodeConfig::default()
    }
}

async fn serve_as_if_from(config: NodeConfig, peer: &str) -> SocketAddr {
    let runtime = NodeRuntime::new_for_testing(config).unwrap();
    let peer: SocketAddr = peer.parse().unwrap();
    let router = build_router(runtime).layer(Extension(ConnectInfo(peer)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await });
    addr
}

async fn get(url: String, headers: &[(&str, &str)]) -> u16 {
    let mut request = reqwest::Client::new().get(url);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request.send().await.unwrap().status().as_u16()
}

#[tokio::test]
async fn a_node_reachable_from_the_network_needs_both_secrets() {
    let jail = TempDir::new().unwrap();
    let (token, jwt) = (Some("token".to_owned()), Some(SECRET.to_owned()));
    for bind in ["0.0.0.0:0", "[::]:0", "[::ffff:0.0.0.0]:0"] {
        for (api_token, jwt_secret, named) in [
            (None, None, "--api-token"),
            (token.clone(), None, "--jwt-secret"),
            (None, jwt.clone(), "--api-token"),
            (Some(String::new()), jwt.clone(), "--api-token"),
        ] {
            let runtime = NodeRuntime::new_for_testing(NodeConfig {
                bind_addr: bind.parse().unwrap(),
                api_token,
                jwt_secret,
                ..config(&jail)
            })
            .unwrap();
            let refused = NodeServer::bind(runtime).await.err().unwrap();
            assert_eq!(refused.code, ErrorCode::InvalidArgument, "{bind}");
            assert!(refused.message.contains(named), "{}", refused.message);
        }
    }
    let runtime = NodeRuntime::new_for_testing(NodeConfig {
        bind_addr: "0.0.0.0:0".parse().unwrap(),
        api_token: token,
        jwt_secret: jwt,
        ..config(&jail)
    })
    .unwrap();
    let server = NodeServer::bind(runtime).await.unwrap();
    server.shutdown().await;
}

#[test]
fn the_binary_refuses_an_open_bind() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_vanta-node"))
        .args(["serve", "--bind", "0.0.0.0:0"])
        .env_remove("VANTA_API_TOKEN")
        .env_remove("VANTA_JWT_SECRET")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let log = String::from_utf8_lossy(&output.stdout);
    assert!(log.contains("VANTA_API_TOKEN"), "{log}");
}

#[tokio::test]
async fn a_loopback_host_proves_nothing_about_a_remote_peer() {
    let jail = TempDir::new().unwrap();
    for (peer, status) in [
        ("203.0.113.7:4000", 401),
        ("[2001:db8::1]:4000", 401),
        ("[::ffff:10.0.0.2]:4000", 401),
        ("127.0.0.1:4000", 200),
        ("[::1]:4000", 200),
        ("[::ffff:127.0.0.1]:4000", 200),
    ] {
        let node = serve_as_if_from(config(&jail), peer).await;
        for path in ["/v1/control", "/v1/fs/list", "/s/test"] {
            let url = format!("http://{node}{path}");
            let answer = get(url, &[("Host", "localhost")]).await;
            assert_eq!(answer, status, "{path} from {peer}");
        }
        let expected = if status == 200 { 101 } else { 401 };
        let url = format!("ws://{node}/s/test/ws");
        assert_eq!(handshake(&url, None).await, expected, "stream from {peer}");
    }

    let node = serve_as_if_from(config(&jail), "127.0.0.1:4000").await;
    for host in ["evil.example", "localhost.evil.example", "127.0.0.1.nip.io"] {
        let url = format!("http://{node}/v1/control");
        assert_eq!(get(url, &[("Host", host)]).await, 401, "{host}");
    }

    let guarded = NodeConfig {
        api_token: Some("token".to_owned()),
        jwt_secret: Some(SECRET.to_owned()),
        ..config(&jail)
    };
    let node = serve_as_if_from(guarded, "203.0.113.7:4000").await;
    let url = format!("http://{node}/v1/control");
    let bearer = ("Authorization", "Bearer token");
    assert_eq!(get(url.clone(), &[bearer]).await, 200);
    assert_eq!(get(url, &[("Authorization", "Bearer no")]).await, 401);
    assert_eq!(get(format!("http://{node}/s/test"), &[]).await, 401);
}

#[tokio::test]
async fn pages_of_other_sites_cannot_open_live_views() {
    let jail = TempDir::new().unwrap();
    let runtime = NodeRuntime::new_for_testing(config(&jail)).unwrap();
    let server = NodeServer::bind(runtime).await.unwrap();
    let node = server.local_addr();
    let own = format!("http://{node}");
    for origin in [
        "https://evil.com",
        "http://evil.com",
        "https://localhost.evil.com",
        "null",
        "file://",
    ] {
        for route in ["ws", "stream", "rtc"] {
            let url = format!("ws://{node}/s/test/{route}");
            assert_eq!(handshake(&url, Some(origin)).await, 403, "{route} {origin}");
        }
        for path in ["/s/test", "/v1/control"] {
            let url = format!("http://{node}{path}");
            assert_eq!(
                get(url, &[("Origin", origin)]).await,
                403,
                "{path} {origin}"
            );
        }
    }
    let ws = format!("ws://{node}/s/test/ws");
    for origin in [None, Some(own.as_str()), Some("http://localhost:3000")] {
        assert_eq!(handshake(&ws, origin).await, 101, "{origin:?}");
    }
    server.shutdown().await;

    let runtime = NodeRuntime::new_for_testing(NodeConfig {
        allow_origins: vec!["https://app.example.com".to_owned()],
        ..config(&jail)
    })
    .unwrap();
    let server = NodeServer::bind(runtime).await.unwrap();
    let ws = format!("ws://{}/s/test/ws", server.local_addr());
    for (origin, status) in [
        ("https://app.example.com", 101),
        ("https://app.example.com.evil.com", 403),
        ("https://evil.com", 403),
        ("http://localhost:3000", 403),
    ] {
        assert_eq!(handshake(&ws, Some(origin)).await, status, "{origin}");
    }
    server.shutdown().await;
}

#[test]
fn egress_flags_reach_the_policy() {
    use clap::Parser;
    let parse = |args: &[&str]| {
        let Commands::Serve(args) =
            Cli::parse_from(["vanta-node", "serve"].iter().chain(args)).command;
        args.into_node_config().egress_config
    };
    let default = parse(&[]);
    assert_eq!(default.allow, None);
    assert!(!default.allow_private_networks);
    let set = parse(&[
        "--egress-allow",
        "*.example.com",
        "--egress-allow",
        "10.0.0.0/8",
        "--egress-deny",
        "bad.example.com",
        "--egress-allow-private",
    ]);
    let allowed = ["*.example.com", "10.0.0.0/8"].map(str::to_owned);
    assert_eq!(set.allow.as_deref(), Some(&allowed[..]));
    assert_eq!(set.block, ["bad.example.com"]);
    assert!(set.allow_private_networks);
}
