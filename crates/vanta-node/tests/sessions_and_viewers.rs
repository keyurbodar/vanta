mod common;

use common::{Driver, Site, chrome_binary, eventually, node_config, peek};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio_tungstenite::tungstenite::Message;
use vanta_node::{NodeConfig, NodeRuntime, NodeServer};
use vanta_proto::{ControlMode, ErrorCode, ProfileMode, SessionConfig};

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn watch(server: &NodeServer, session: &str, query: &str) -> Socket {
    let url = format!("ws://{}/s/{session}/stream{query}", server.local_addr());
    tokio_tungstenite::connect_async(url)
        .await
        .expect("viewer connects")
        .0
}

async fn next_frame(socket: &mut Socket, patience: Duration) -> Option<Value> {
    let deadline = Instant::now() + patience;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let message = tokio::time::timeout(left, socket.next())
            .await
            .ok()??
            .ok()?;
        let Message::Text(text) = message else {
            continue;
        };
        let message: Value = serde_json::from_str(&text).unwrap();
        if message["type"] == "frame" {
            let ack = json!({ "type": "ack", "seq": message["seq"] });
            socket
                .send(Message::Text(ack.to_string().into()))
                .await
                .unwrap();
            return Some(message);
        }
    }
}

async fn expect_distinct_frames(socket: &mut Socket) {
    let mut seen = HashSet::new();
    let mut last = 0;
    while let Some(frame) = next_frame(socket, Duration::from_millis(1_000)).await {
        let seq = frame["seq"].as_u64().unwrap();
        assert!(seq > last, "sequence went from {last} to {seq}");
        last = seq;
        let at = frame["metadata"]["timestamp"].to_string();
        assert!(seen.insert(at), "repeated frame: {}", frame["metadata"]);
    }
    assert!(seen.len() >= 3, "only {} frames", seen.len());
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_creates_share_one_browser_and_block_nobody() {
    let Some(chrome) = chrome_binary() else {
        return;
    };
    let jail = TempDir::new().unwrap();
    let runtime = NodeRuntime::new(node_config(chrome, &jail)).unwrap();
    let browsers = runtime.browsers();
    let create = |id: &str, token| {
        let (browsers, id) = (browsers.clone(), id.to_owned());
        tokio::spawn(async move {
            browsers
                .create_session(id, SessionConfig::default(), token)
                .await
        })
    };

    let creates: Vec<_> = (0..8).map(|_| create("one", 5)).collect();
    eventually("the reservation", || {
        browsers.list_sessions() == [json!({ "id": "one", "state": "starting" })]
    })
    .await;

    let asked = Instant::now();
    assert_eq!(browsers.active_session_count().await, 1);
    let stale = browsers
        .create_session("one".to_owned(), SessionConfig::default(), 4)
        .await;
    assert_eq!(stale.unwrap_err().code, ErrorCode::LeaseConflict);
    assert!(asked.elapsed() < Duration::from_millis(100));
    for create in creates {
        assert!(create.await.unwrap().unwrap());
    }

    assert_eq!(runtime.warm_pool_stats().cold_misses, 1);

    let doomed = create("two", 1);
    eventually("the second reservation", || {
        browsers.list_sessions().len() == 2
    })
    .await;
    browsers.close_session("two", 1).await.unwrap();
    assert_eq!(doomed.await.unwrap().unwrap_err().code, ErrorCode::NotReady);
    assert_eq!(browsers.list_sessions().len(), 1);

    let one = Driver::new(&runtime, "one");
    let waiting = tokio::spawn(async move { one.run("wait", json!({ "ms": 10_000 })).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let other = Driver::new(&runtime, "three");
    other.ok("open", json!({ "url": "about:blank" })).await;
    let closing = Instant::now();
    browsers.close_session("one", 5).await.unwrap();
    assert!(closing.elapsed() < Duration::from_secs(8));
    waiting.abort();
    runtime.shutdown().await;
    let late = browsers
        .create_session("late".to_owned(), SessionConfig::default(), 0)
        .await;
    assert_eq!(late.unwrap_err().code, ErrorCode::NotReady);
}

#[tokio::test(flavor = "multi_thread")]
async fn viewers_share_one_capture_and_see_only_their_session() {
    let Some(chrome) = chrome_binary() else {
        return;
    };
    let page = "<body style='margin:0'><button id=b style='width:300px;height:300px' onclick='n.textContent++'>b</button><h1 id=n>0</h1>";
    let site = Site::start(vec![("/", "text/html", page.into())]).await;
    let jail = TempDir::new().unwrap();
    let runtime = NodeRuntime::new(node_config(chrome, &jail)).unwrap();
    let server = NodeServer::bind(runtime.clone()).await.unwrap();
    let browser = Driver::new(&runtime, "a");
    browser.ok("open", json!({ "url": site.url("/") })).await;

    let patience = Duration::from_secs(5);
    let mut agent_side = watch(&server, "a", "?ro=1").await;
    assert!(next_frame(&mut agent_side, patience).await.is_some());

    let mut human = watch(&server, "a", "").await;
    assert!(next_frame(&mut human, patience).await.is_some());
    let mut stranger = watch(&server, "b", "?ro=1").await;

    let animate = tokio::spawn(async move {
        for _ in 0..10 {
            browser.eval("void n.textContent++").await;
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
        browser
    });

    tokio::join!(
        expect_distinct_frames(&mut agent_side),
        expect_distinct_frames(&mut human)
    );
    let browser = animate.await.unwrap();
    assert!(
        next_frame(&mut stranger, Duration::from_millis(300))
            .await
            .is_none(),
        "a viewer of another session saw this one"
    );

    let click = |kind| json!({ "type": "input_mouse", "eventType": kind, "x": 100, "y": 100, "button": "left", "clickCount": 1 });
    let before = browser.eval("+n.textContent").await.as_i64().unwrap();
    for kind in ["mousePressed", "mouseReleased"] {
        human
            .send(Message::Text(click(kind).to_string().into()))
            .await
            .unwrap();
    }
    eventually("human control", || {
        runtime.control("a").mode() == ControlMode::HumanControl
    })
    .await;
    let refused = browser.run("click", json!({ "target": "#b" })).await;
    assert_eq!(refused.unwrap_err().code, ErrorCode::HumanTakeoverActive);
    human.close(None).await.unwrap();
    eventually("agent control", || {
        runtime.control("a").mode() == ControlMode::AgentActive
    })
    .await;
    assert_eq!(browser.eval("+n.textContent").await, before + 1);
    assert_eq!(runtime.screencasts().viewer_count(), 2);

    while next_frame(&mut agent_side, Duration::from_millis(300))
        .await
        .is_some()
    {}
    browser
        .ok("tab", json!({ "action": "new", "url": site.url("/") }))
        .await;
    assert!(next_frame(&mut agent_side, patience).await.is_some());

    drop((agent_side, stranger));
    eventually("the captures' end", || {
        runtime.screencast_hub("a").is_none() && runtime.screencast_hub("b").is_none()
    })
    .await;
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sessions_start_from_the_warm_pool() {
    let Some(chrome) = chrome_binary() else {
        return;
    };
    let jail = TempDir::new().unwrap();
    let runtime = NodeRuntime::new(NodeConfig {
        warm_pool_min: 1,
        ..node_config(chrome, &jail)
    })
    .unwrap();
    let stats = || runtime.health().warm_pool_stats;
    eventually("a warm browser", || stats().idle == 1).await;
    let browser = Driver::new(&runtime, "warm");
    browser.ok("open", json!({ "url": "about:blank" })).await;
    assert_eq!((stats().warm_hits, stats().cold_misses), (1, 0));
    eventually("a replacement", || stats().idle == 1 && stats().booted == 2).await;

    let refused = browser
        .run("open", json!({ "url": "http://169.254.169.254/" }))
        .await;
    assert_eq!(refused.unwrap_err().code, ErrorCode::SsrfBlocked);
    runtime.shutdown().await;
    assert_eq!(stats().idle, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_profile_outlives_its_session() {
    let Some(chrome) = chrome_binary() else {
        return;
    };
    let site = Site::start(vec![("/", "text/html", "<p>hi".into())]).await;
    let (jail, profiles) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let runtime = NodeRuntime::new(NodeConfig {
        profile_root: Some(profiles.path().to_path_buf()),
        ..node_config(chrome, &jail)
    })
    .unwrap();
    let browsers = runtime.browsers();
    let with = |profile: Option<&str>, profile_mode| SessionConfig {
        profile: profile.map(str::to_owned),
        profile_mode,
        ..SessionConfig::default()
    };
    let read = "[document.cookie,localStorage.k||'']";

    let writer = with(Some("me"), ProfileMode::ReadWrite);
    browsers
        .create_session("w".to_owned(), writer.clone(), 2)
        .await
        .unwrap();
    let browser = Driver::new(&runtime, "w");
    browser.ok("open", json!({ "url": site.url("/") })).await;
    browser
        .eval("void(document.cookie='c=1;max-age=9999',localStorage.k='v')")
        .await;

    let second = browsers
        .create_session("w2".to_owned(), writer.clone(), 3)
        .await;
    assert_eq!(second.unwrap_err().code, ErrorCode::LeaseConflict);
    runtime.close_session("w", 2).await.unwrap();

    for (id, profile, mode, token, expected) in [
        ("fork", Some("me"), ProfileMode::Fork, 0, ["c=1", "v"]),
        ("again", Some("me"), ProfileMode::ReadWrite, 3, ["c=1", "v"]),
        ("other", Some("you"), ProfileMode::ReadWrite, 1, ["", ""]),
        ("none", None, ProfileMode::ReadWrite, 0, ["", ""]),
    ] {
        browsers
            .create_session(id.to_owned(), with(profile, mode), token)
            .await
            .unwrap();
        let browser = Driver::new(&runtime, id);
        browser.ok("open", json!({ "url": site.url("/") })).await;
        assert_eq!(browser.eval(read).await, json!(expected), "{id}");
        runtime.close_session(id, token).await.unwrap();
    }

    let stale = browsers.create_session("w".to_owned(), writer, 2).await;
    assert_eq!(stale.unwrap_err().code, ErrorCode::LeaseConflict);
    runtime.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_takeover_stops_a_command_between_two_keystrokes() {
    let Some(chrome) = chrome_binary() else {
        return;
    };
    let page = "<input id=i><button id=b onclick='clicks++'>b</button><script>keys=0;clicks=0;\
        for(const t of ['keydown','keyup'])addEventListener(t,()=>keys++)</script>";
    let site = Site::start(vec![("/", "text/html", page.into())]).await;
    let jail = TempDir::new().unwrap();
    let runtime = NodeRuntime::new(node_config(chrome, &jail)).unwrap();
    let server = NodeServer::bind(runtime.clone()).await.unwrap();
    let post = async |what: &str| {
        let url = format!(
            "http://{}/v1/control/{what}?session_id=t",
            server.local_addr()
        );
        let answer = reqwest::Client::new().post(url).send().await.unwrap();
        assert!(answer.status().is_success());
    };
    let driver = || Driver::new(&runtime, "t");
    driver().ok("open", json!({ "url": site.url("/") })).await;

    let text = "x".repeat(500);
    let typing = tokio::spawn({
        let (browser, args) = (driver(), json!({ "target": "#i", "text": text }));
        async move { browser.run("type", args).await }
    });
    let typed = async || {
        let state = peek(&runtime, "t", "[i.value.length,keys]").await;
        (state[0].as_u64().unwrap(), state[1].as_u64().unwrap())
    };
    while typed().await.0 < 10 {
        assert!(!typing.is_finished());
    }

    let clicking = tokio::spawn({
        let browser = driver();
        async move { browser.run("click", json!({ "target": "#b" })).await }
    });
    tokio::time::sleep(Duration::from_millis(5)).await;
    post("takeover").await;

    let at_takeover = typed().await;
    assert!(at_takeover.0 < 500, "typing was over too soon");
    for stopped in [typing, clicking] {
        let error = stopped.await.unwrap().unwrap_err();
        assert_eq!(error.code, ErrorCode::HumanTakeoverActive);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(typed().await, at_takeover);
    assert_eq!(peek(&runtime, "t", "clicks").await, 0);

    post("release").await;
    driver()
        .ok("type", json!({ "target": "#i", "text": "y" }))
        .await;
    assert_eq!(typed().await.0, at_takeover.0 + 1);
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn session_command_takeover_release_and_read_only_work_end_to_end() {
    let Some(chrome) = chrome_binary() else {
        return;
    };
    let page = "<input id=i><script>keys=0;\
        for(const t of ['keydown','keyup'])addEventListener(t,()=>keys++)</script>";
    let site = Site::start(vec![("/", "text/html", page.into())]).await;
    let jail = TempDir::new().unwrap();
    let runtime = NodeRuntime::new(node_config(chrome, &jail)).unwrap();
    let server = NodeServer::bind(runtime.clone()).await.unwrap();
    let driver = || Driver::new(&runtime, "cmd");
    driver().ok("open", json!({ "url": site.url("/") })).await;

    let mut writable = watch(&server, "cmd", "").await;
    assert!(
        next_frame(&mut writable, Duration::from_secs(5))
            .await
            .is_some()
    );

    let text = "z".repeat(500);
    let typing = tokio::spawn({
        let (browser, args) = (driver(), json!({ "target": "#i", "text": text }));
        async move { browser.run("type", args).await }
    });
    let typed = async || {
        let state = peek(&runtime, "cmd", "[i.value.length,keys]").await;
        (state[0].as_u64().unwrap(), state[1].as_u64().unwrap())
    };
    while typed().await.0 < 10 {
        assert!(!typing.is_finished());
    }

    let taken = driver()
        .ok("session", json!({ "action": "takeover" }))
        .await;
    assert_eq!(taken["session_id"], "cmd");
    assert_eq!(taken["control_mode"], "human-control");
    assert!(taken["generation"].as_u64().unwrap() >= 1);

    let at_takeover = typed().await;
    assert!(at_takeover.0 < 500, "typing was over too soon");
    let err = typing.await.unwrap().unwrap_err();
    assert_eq!(err.code, ErrorCode::HumanTakeoverActive);
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(typed().await, at_takeover);

    let released = driver().ok("session", json!({ "action": "release" })).await;
    assert_eq!(released["session_id"], "cmd");
    assert_eq!(released["control_mode"], "agent-active");
    assert!(released["generation"].as_u64().unwrap() > taken["generation"].as_u64().unwrap());

    driver()
        .ok("type", json!({ "target": "#i", "text": "q" }))
        .await;
    assert_eq!(typed().await.0, at_takeover.0 + 1);

    let locked = driver()
        .ok("session", json!({ "action": "read_only" }))
        .await;
    assert_eq!(locked["session_id"], "cmd");
    assert_eq!(locked["control_mode"], "read-only-locked");
    eventually("writable viewer dropped", || {
        runtime.screencasts().viewer_count() == 0
    })
    .await;
    let refused = driver()
        .run("session", json!({ "action": "takeover" }))
        .await;
    assert_eq!(refused.unwrap_err().code, ErrorCode::ReadOnlyViolation);
    drop(writable);
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_viewer_leaving_does_not_undo_a_confirmed_takeover() {
    let Some(chrome) = chrome_binary() else {
        return;
    };
    let site = Site::start(vec![("/", "text/html", "<p>hi".into())]).await;
    let jail = TempDir::new().unwrap();
    let runtime = NodeRuntime::new(node_config(chrome, &jail)).unwrap();
    let server = NodeServer::bind(runtime.clone()).await.unwrap();
    let browser = Driver::new(&runtime, "race");
    browser.ok("open", json!({ "url": site.url("/") })).await;
    let press = json!({ "type": "input_mouse", "eventType": "mousePressed", "x": 9, "y": 9, "button": "left", "clickCount": 1 });
    let control = runtime.control("race");
    let mut kept = 0;
    for round in 0..50 {
        let mut viewer = watch(&server, "race", "").await;
        assert!(
            next_frame(&mut viewer, Duration::from_secs(5))
                .await
                .is_some()
        );
        viewer
            .send(Message::Text(press.to_string().into()))
            .await
            .unwrap();

        if round % 2 == 0 {
            eventually("the viewer's control", || {
                control.mode() == ControlMode::HumanControl
            })
            .await;
        }
        viewer.close(None).await.unwrap();
        let taken = browser.ok("session", json!({ "action": "takeover" })).await;
        assert_eq!(taken["control_mode"], "human-control");
        eventually("the viewer's end", || {
            runtime.screencasts().viewer_count() == 0
        })
        .await;
        kept += usize::from(control.mode() == ControlMode::HumanControl);
        browser.ok("session", json!({ "action": "release" })).await;
    }
    assert_eq!(kept, 50);
    drop(control);
    server.shutdown().await;
}
