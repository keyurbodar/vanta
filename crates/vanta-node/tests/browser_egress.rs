mod common;

use common::{Driver, Site, chrome_binary, node_config};
use serde_json::json;
use std::time::Duration;
use tempfile::TempDir;
use vanta_node::NodeRuntime;
use vanta_policy::{EgressConfig, NetworkEgressPolicy};
use vanta_proto::{ErrorCode, SessionConfig};

const SETTLE: Duration = Duration::from_millis(400);

#[tokio::test(flavor = "multi_thread")]
async fn pages_cannot_reach_private_addresses_under_the_strict_policy() {
    let Some(chrome) = chrome_binary() else {
        return;
    };
    let secret = Site::start(vec![("/secret", "text/html", "<h1>secret</h1>".into())]).await;
    let jail = TempDir::new().unwrap();
    let mut config = node_config(chrome, &jail);
    config.egress_config = EgressConfig::default();
    let runtime = NodeRuntime::new(config).unwrap();
    let browser = Driver::new(&runtime, "strict");
    browser.ok("open", json!({ "url": "about:blank" })).await;

    let direct = secret.url("/secret");
    let rebound = format!("http://127.0.0.1.nip.io:{}/secret", secret.addr.port());
    let decimal = format!("http://2130706433:{}/secret", secret.addr.port());
    for url in [&direct, &decimal] {
        browser.eval(&format!("void(location.href='{url}')")).await;
        tokio::time::sleep(SETTLE).await;
        let page = browser
            .eval("location.href + document.body.innerText")
            .await;
        assert!(!page.as_str().unwrap().contains("secret</h1>"), "{page}");
        assert_eq!(secret.request_count(), 0, "navigation to {url} got through");
    }

    browser.ok("open", json!({ "url": "about:blank" })).await;
    browser
        .eval(&format!(
            "(()=>{{const u='{direct}';fetch(u,{{mode:'no-cors'}}).catch(()=>0);
              navigator.sendBeacon?.(u);
              for(const t of ['img','iframe','script']){{const e=document.createElement(t);e.src=u;document.body.append(e)}}
              const f=document.createElement('form');f.action=u;f.target='_blank';f.method='post';document.body.append(f);f.submit();
              open(u);
              new Worker(URL.createObjectURL(new Blob(['fetch(\"'+u+'\",{{mode:\"no-cors\"}})'])));}})()"
        ))
        .await;
    tokio::time::sleep(SETTLE * 2).await;
    assert_eq!(secret.request_count(), 0, "a page request got through");

    for url in [direct.as_str(), "http://169.254.169.254/latest/meta-data/"] {
        let refused = browser.run("open", json!({ "url": url })).await;
        assert_eq!(refused.unwrap_err().code, ErrorCode::SsrfBlocked, "{url}");
    }

    match browser.run("open", json!({ "url": rebound })).await {
        Err(error) if error.code == ErrorCode::NotFound || error.code == ErrorCode::Timeout => {
            eprintln!("no DNS: rebinding through nip.io not exercised");
        }
        outcome => {
            assert_eq!(outcome.unwrap_err().code, ErrorCode::SsrfBlocked);
            browser
                .eval(&format!("void(location.href='{rebound}')"))
                .await;
            tokio::time::sleep(SETTLE * 2).await;
        }
    }
    assert_eq!(secret.request_count(), 0);
    runtime.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_policy_change_applies_to_running_sessions() {
    let Some(chrome) = chrome_binary() else {
        return;
    };
    let site = Site::start(vec![
        ("/", "text/html", "<title>home</title>".into()),
        ("/data", "text/plain", "data".into()),
    ])
    .await;
    let jail = TempDir::new().unwrap();
    let runtime = NodeRuntime::new(node_config(chrome, &jail)).unwrap();
    let browser = Driver::new(&runtime, "live");
    browser.ok("open", json!({ "url": site.url("/") })).await;
    let fetch = "fetch('/data').then(r=>r.text()).catch(()=>'refused')";
    assert_eq!(browser.eval(fetch).await, "data");

    runtime.set_egress_policy(NetworkEgressPolicy { filtered: true });
    assert_eq!(browser.eval(fetch).await, "refused");
    let refused = browser.run("open", json!({ "url": site.url("/") })).await;
    assert_eq!(refused.unwrap_err().code, ErrorCode::SsrfBlocked);
    assert_eq!(site.requests_for("/data").len(), 1);

    runtime.set_egress_policy(NetworkEgressPolicy { filtered: false });
    browser.ok("open", json!({ "url": site.url("/") })).await;
    assert_eq!(browser.eval(fetch).await, "data");
    runtime.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_redirect_to_a_forbidden_host_is_refused() {
    let Some(chrome) = chrome_binary() else {
        return;
    };
    let site = Site::start(vec![(
        "/go",
        "http://169.254.169.254/latest/meta-data/",
        String::new(),
    )])
    .await;
    let jail = TempDir::new().unwrap();
    let runtime = NodeRuntime::new(node_config(chrome, &jail)).unwrap();
    let browser = Driver::new(&runtime, "redirect");
    let refused = browser.run("open", json!({ "url": site.url("/go") })).await;
    assert_eq!(refused.unwrap_err().code, ErrorCode::SsrfBlocked);
    assert_eq!(site.requests_for("/go").len(), 1);
    runtime.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sockets_and_turn_cannot_reach_private_addresses_under_the_strict_policy() {
    let Some(chrome) = chrome_binary() else {
        return;
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let udp = tokio::net::UdpSocket::bind(("127.0.0.1", port))
        .await
        .unwrap();
    let probe = format!(
        "(async()=>{{
          const socket=new WebSocket('ws://127.0.0.1:{port}/');
          await new Promise(done=>{{socket.onerror=socket.onopen=done;setTimeout(done,1500)}});
          const servers=['turn:127.0.0.1:{port}?transport=tcp','turn:127.0.0.1:{port}?transport=udp','stun:127.0.0.1:{port}'];
          const peer=new RTCPeerConnection({{iceServers:servers.map(urls=>urls[0]=='t'?{{urls,username:'u',credential:'c'}}:{{urls}})}});
          peer.createDataChannel('x');
          await peer.setLocalDescription(await peer.createOffer());
          await new Promise(done=>setTimeout(done,1500));
          return socket.readyState}})()"
    );

    for strict in [true, false] {
        let jail = TempDir::new().unwrap();
        let mut config = node_config(chrome.clone(), &jail);
        if strict {
            config.egress_config = EgressConfig::default();
        }
        let runtime = NodeRuntime::new(config).unwrap();
        let browser = Driver::new(&runtime, "sockets");
        browser.ok("open", json!({ "url": "about:blank" })).await;
        let dialled = async {
            let mut connections = Vec::new();
            loop {
                connections.push(listener.accept().await.unwrap().0);

                if connections.len() == 2 {
                    return;
                }
            }
        };
        if strict {
            let mut packet = [0; 1];
            tokio::select! {
                _ = browser.eval(&probe) => {}
                _ = listener.accept() => panic!("a page opened a TCP connection to loopback"),
                _ = udp.recv_from(&mut packet) => panic!("a page sent UDP to loopback"),
            }
        } else {
            let (_, arrived) = tokio::join!(
                browser.eval(&probe),
                tokio::time::timeout(Duration::from_secs(10), dialled)
            );
            assert!(arrived.is_ok(), "the probe itself does not work");
        }
        runtime.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sessions_own_proxy_does_not_get_around_the_allowlist() {
    let Some(chrome) = chrome_binary() else {
        return;
    };

    const LISTED: &str = "http://127.0.0.1:8479/page";
    let upstream = Site::start(vec![(LISTED, "text/html", "<h1>by proxy</h1>".into())]).await;
    let jail = TempDir::new().unwrap();
    let mut config = node_config(chrome, &jail);
    config.egress_config.allow = Some(vec!["127.0.0.1".into()]);
    let runtime = NodeRuntime::new(config).unwrap();
    let proxied = |proxy: String| SessionConfig {
        proxy_url: Some(proxy),
        ..SessionConfig::default()
    };
    runtime
        .browsers()
        .create_session(
            "p".to_owned(),
            proxied(format!("http://agent:hunter2@{}", upstream.addr)),
            0,
        )
        .await
        .unwrap();
    let browser = Driver::new(&runtime, "p");
    browser.ok("open", json!({ "url": LISTED })).await;
    assert_eq!(browser.eval("document.body.innerText").await, "by proxy");
    let seen = upstream.requests_for(LISTED).remove(0);

    assert!(
        seen.to_ascii_lowercase()
            .contains("proxy-authorization: basic ywdlbnq6ahvudgvymg=="),
        "{seen}"
    );

    let refused = browser
        .run("open", json!({ "url": "http://127.0.0.2:8479/page" }))
        .await;
    assert_eq!(refused.unwrap_err().code, ErrorCode::PolicyDenied);

    let socket = |host: &str| {
        format!(
            "new Promise(d=>{{const s=new WebSocket('ws://{host}:8479/');s.onerror=s.onopen=()=>d(1)}})"
        )
    };
    browser.eval(&socket("127.0.0.2")).await;
    assert!(
        upstream.requests_targeting("127.0.0.2").is_empty(),
        "a forbidden host got out: {:?}",
        upstream.requests_targeting("127.0.0.2")
    );
    browser.eval(&socket("127.0.0.1")).await;
    assert_eq!(upstream.requests_for("127.0.0.1:8479").len(), 1);

    for args in [json!({ "action": "list" }), json!({ "action": "inspect" })] {
        let shown = browser.ok("session", args).await.to_string();
        assert!(
            shown.contains(&format!("http://{}", upstream.addr)),
            "{shown}"
        );
        assert!(
            !shown.contains("hunter2") && !shown.contains("agent"),
            "{shown}"
        );
    }

    for unusable in [
        "http://agent:hunter2@127.0.0.2:1",
        "gopher://agent:hunter2@h:1",
    ] {
        let refused = runtime
            .browsers()
            .create_session("q".to_owned(), proxied(unusable.to_owned()), 0)
            .await;
        let refused = format!("{:?}", refused.unwrap_err());
        assert!(!refused.contains("hunter2"), "{refused}");
    }
    runtime.shutdown().await;
}
