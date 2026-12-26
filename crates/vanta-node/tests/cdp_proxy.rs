mod common;

use common::{Driver, Site, chrome_binary, handshake, node_config, peek};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::time::Duration;
use tempfile::TempDir;
use tokio_tungstenite::tungstenite::Message;
use vanta_node::{CdpProxy, NodeConfig, NodeRuntime};

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct Client {
    socket: Socket,
    next_id: u64,

    unread: Vec<Value>,
}

impl Client {
    async fn attach(url: &str) -> Self {
        let (socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        Self {
            socket,
            next_id: 1,
            unread: Vec::new(),
        }
    }

    async fn send(&mut self, session: Option<&str>, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let mut request = json!({ "id": id, "method": method, "params": params });
        if let Some(session) = session {
            request["sessionId"] = json!(session);
        }
        let request = Message::Text(request.to_string().into());
        self.socket.send(request).await.unwrap();
        id
    }

    #[track_caller]
    fn find(
        &mut self,
        what: String,
        wanted: impl Fn(&Value) -> bool,
    ) -> impl Future<Output = Value> {
        let caller = std::panic::Location::caller();
        async move {
            if let Some(known) = self.unread.iter().position(&wanted) {
                return self.unread.remove(known);
            }
            let found = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let Message::Text(text) = self.socket.next().await.unwrap().unwrap() else {
                        continue;
                    };
                    let message: Value = serde_json::from_str(&text).unwrap();
                    if wanted(&message) {
                        return message;
                    }
                    self.unread.push(message);
                }
            });
            match found.await {
                Ok(message) => message,
                Err(_) => panic!("{caller}: no {what}"),
            }
        }
    }

    #[track_caller]
    fn answer(&mut self, id: u64) -> impl Future<Output = Value> {
        self.find(format!("answer to {id}"), move |message| {
            message["id"] == id
        })
    }

    #[track_caller]
    fn event(&mut self, method: &str) -> impl Future<Output = Value> {
        let method = method.to_owned();
        let event = self.find(method.clone(), move |message| message["method"] == method);
        async { event.await["params"].take() }
    }

    async fn call(&mut self, session: Option<&str>, method: &str, params: Value) -> Value {
        let id = self.send(session, method, params).await;
        self.answer(id).await
    }

    async fn ok(&mut self, session: Option<&str>, method: &str, params: Value) -> Value {
        let id = self.send(session, method, params).await;
        self.succeeds(id).await
    }

    #[track_caller]
    fn succeeds(&mut self, id: u64) -> impl Future<Output = Value> {
        let answer = self.answer(id);
        async {
            let mut answer = answer.await;
            assert!(answer.get("error").is_none(), "{answer}");
            answer["result"].take()
        }
    }
}

struct Tab {
    runtime: NodeRuntime,
    client: Client,
    session: String,
    _proxy: CdpProxy,
    _jail: TempDir,
}

impl Tab {
    async fn open(chrome: std::path::PathBuf, url: &str) -> Self {
        let jail = TempDir::new().unwrap();
        let runtime = NodeRuntime::new(node_config(chrome, &jail)).unwrap();
        let proxy = CdpProxy::bind(runtime.clone(), 0).await.unwrap();
        let browser = Driver::new(&runtime, "s");
        browser.ok("open", json!({ "url": url })).await;
        let (_, pages) = get(&proxy, "/json/list").await;
        let url = pages[0]["webSocketDebuggerUrl"].as_str().unwrap();
        let mut client = Client::attach(url).await;
        let target = json!({ "targetId": pages[0]["id"], "flatten": true });
        let attached = client.ok(None, "Target.attachToTarget", target).await;
        let session = attached["sessionId"].as_str().unwrap().to_owned();
        client.ok(Some(&session), "Page.enable", json!({})).await;
        Self {
            runtime,
            client,
            session,
            _proxy: proxy,
            _jail: jail,
        }
    }

    async fn send(&mut self, method: &str, params: Value) -> u64 {
        self.client.send(Some(&self.session), method, params).await
    }

    async fn ok(&mut self, method: &str, params: Value) -> Value {
        self.client.ok(Some(&self.session), method, params).await
    }

    async fn mouse(&mut self, kind: &str) -> u64 {
        let at = json!({ "type": kind, "x": 50, "y": 50, "button": "left", "clickCount": 1 });
        self.send("Input.dispatchMouseEvent", at).await
    }

    async fn peek(&self, expression: &str) -> Value {
        peek(&self.runtime, "s", expression).await
    }
}

async fn silent_server() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok(connection) = listener.accept().await {
            held.push(connection);
        }
    });
    url
}

async fn get(proxy: &CdpProxy, path: &str) -> (u16, Value) {
    let answer = reqwest::get(format!("http://{}{path}", proxy.local_addr()))
        .await
        .unwrap();
    (answer.status().as_u16(), answer.json().await.unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cdp_client_drives_a_session_until_a_person_takes_over() {
    let Some(chrome) = chrome_binary() else {
        return;
    };
    let page = "<title>t</title><input id=i autofocus>";
    let site = Site::start(vec![("/", "text/html", page.into())]).await;
    let jail = TempDir::new().unwrap();
    let runtime = NodeRuntime::new(node_config(chrome, &jail)).unwrap();
    let proxy = CdpProxy::bind(runtime.clone(), 0).await.unwrap();
    assert!(proxy.local_addr().ip().is_loopback());
    assert_eq!(get(&proxy, "/json/version").await.0, 503);

    let browser = Driver::new(&runtime, "one two");
    browser.ok("open", json!({ "url": site.url("/") })).await;

    let (status, version) = get(&proxy, "/json/version/").await;
    assert_eq!(status, 200);
    assert!(version["Browser"].as_str().unwrap().contains("Chrome/"));
    let url = version["webSocketDebuggerUrl"].as_str().unwrap();
    assert_eq!(
        url,
        format!("ws://{}/devtools/browser/one%20two", proxy.local_addr())
    );
    let (_, pages) = get(&proxy, "/json/list").await;
    assert_eq!(pages[0]["url"], site.url("/"));
    assert_eq!(pages[0]["webSocketDebuggerUrl"], url);

    assert_eq!(handshake(url, Some("http://127.0.0.1")).await, 403);
    let nobody = format!("ws://{}/devtools/browser/nobody", proxy.local_addr());
    assert_eq!(handshake(&nobody, None).await, 503);

    let mut client = Client::attach(url).await;
    let attached = client
        .call(
            None,
            "Target.attachToTarget",
            json!({ "targetId": pages[0]["id"], "flatten": true }),
        )
        .await;
    let session = attached["result"]["sessionId"].as_str().unwrap().to_owned();
    let tab = Some(session.as_str());
    let title = json!({ "expression": "document.title" });
    let answer = client.call(tab, "Runtime.evaluate", title.clone()).await;
    assert_eq!(answer["result"]["result"]["value"], "t");
    let type_a = json!({ "text": "a" });
    client
        .call(
            tab,
            "Runtime.evaluate",
            json!({ "expression": "i.focus()" }),
        )
        .await;
    let answer = client.call(tab, "Input.insertText", type_a.clone()).await;
    assert!(answer.get("error").is_none(), "{answer}");

    let context = json!({ "proxyServer": "http://127.0.0.1:1" });
    let answer = client
        .call(None, "Target.createBrowserContext", context)
        .await;
    assert_eq!(answer["error"]["data"], "policy_denied");

    let control = runtime.control("one two");
    control.take_over().await.unwrap();
    for (method, params) in [
        ("Input.insertText", type_a.clone()),
        ("Page.navigate", json!({ "url": "about:blank" })),
    ] {
        let answer = client.call(tab, method, params).await;
        assert_eq!(answer["error"]["data"], "human_takeover_active", "{answer}");
    }

    let answer = client.call(tab, "Runtime.evaluate", title).await;
    assert_eq!(answer["result"]["result"]["value"], "t");
    assert_eq!(peek(&runtime, "one two", "i.value").await, "a");

    control.release_human_control().unwrap();
    client.call(tab, "Input.insertText", type_a).await;
    assert_eq!(peek(&runtime, "one two", "i.value").await, "aa");

    let mut other = Client::attach(url).await;
    let answer = other.call(None, "Browser.getVersion", json!({})).await;
    assert!(answer["result"]["product"].is_string());
    drop(control);
    runtime.close_session("one two", 0).await.unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(message)) = other.socket.next().await {
            if message.is_close() {
                break;
            }
        }
    });
    ended.await.unwrap();
    runtime.shutdown().await;
}

#[tokio::test]
async fn a_configured_api_token_guards_cdp_as_well() {
    let jail = TempDir::new().unwrap();
    let runtime = NodeRuntime::new_for_testing(NodeConfig {
        jail_root: jail.path().to_path_buf(),
        api_token: Some("secret".to_owned()),
        ..NodeConfig::default()
    })
    .unwrap();
    let proxy = CdpProxy::bind(runtime, 0).await.unwrap();
    let url = format!("http://{}/json/list", proxy.local_addr());
    let client = reqwest::Client::new();
    assert_eq!(client.get(&url).send().await.unwrap().status(), 401);
    let answer = client.get(&url).bearer_auth("secret").send().await.unwrap();
    assert_eq!(answer.status(), 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn takeover_stops_pipelined_cdp_keystrokes_mid_stream() {
    let Some(chrome) = chrome_binary() else {
        return;
    };
    const TOTAL: u64 = 200;
    let page =
        "<input id=i autofocus><script>keys=0;addEventListener('keydown',()=>keys++)</script>";
    let site = Site::start(vec![("/", "text/html", page.into())]).await;
    let jail = TempDir::new().unwrap();
    let runtime = NodeRuntime::new(node_config(chrome, &jail)).unwrap();
    let proxy = CdpProxy::bind(runtime.clone(), 0).await.unwrap();
    let browser = Driver::new(&runtime, "pipe");
    browser.ok("open", json!({ "url": site.url("/") })).await;

    let (_, version) = get(&proxy, "/json/version").await;
    let url = version["webSocketDebuggerUrl"].as_str().unwrap();
    let (_, pages) = get(&proxy, "/json/list").await;
    let mut client = Client::attach(url).await;
    let attached = client
        .call(
            None,
            "Target.attachToTarget",
            json!({ "targetId": pages[0]["id"], "flatten": true }),
        )
        .await;
    let session = attached["result"]["sessionId"].as_str().unwrap().to_owned();
    client
        .call(
            Some(session.as_str()),
            "Runtime.evaluate",
            json!({ "expression": "i.focus()" }),
        )
        .await;

    let first_id = client.next_id;
    let (mut ws_tx, mut ws_rx) = client.socket.split();

    let sender = tokio::spawn(async move {
        for offset in 0..TOTAL {
            let req = json!({
                "id": first_id + offset,
                "sessionId": session,
                "method": "Input.dispatchKeyEvent",
                "params": { "type": "keyDown", "text": "a", "key": "a", "code": "KeyA" }
            });
            ws_tx
                .feed(Message::Text(req.to_string().into()))
                .await
                .unwrap();
        }
        ws_tx.flush().await.unwrap();
        ws_tx
    });

    let reader = tokio::spawn(async move {
        let mut succeeded = 0u64;
        let mut refused = 0u64;
        let last_id = first_id + TOTAL - 1;
        while succeeded + refused < TOTAL {
            let frame = tokio::time::timeout(Duration::from_secs(15), ws_rx.next())
                .await
                .expect("timed out waiting for CDP replies")
                .expect("stream ended")
                .expect("ws error");
            let Message::Text(text) = frame else {
                continue;
            };
            let msg: Value = serde_json::from_str(&text).unwrap();
            let Some(id) = msg["id"].as_u64() else {
                continue;
            };
            if (first_id..=last_id).contains(&id) {
                if msg.get("error").is_none() {
                    succeeded += 1;
                } else {
                    assert_eq!(msg["error"]["data"], "human_takeover_active", "{msg}");
                    refused += 1;
                }
            }
        }
        (succeeded, refused)
    });

    let state = async || {
        let v = peek(&runtime, "pipe", "[i.value.length, keys]").await;
        (v[0].as_u64().unwrap(), v[1].as_u64().unwrap())
    };
    while state().await.1 < 5 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    runtime.control("pipe").take_over().await.unwrap();
    let at_takeover = state().await;
    assert!(
        at_takeover.1 < TOTAL,
        "pipeline drained before takeover ({at_takeover:?})"
    );

    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(state().await, at_takeover);

    let _ws_tx = sender.await.unwrap();
    let (succeeded, refused) = reader.await.unwrap();
    assert_eq!(succeeded + refused, TOTAL);
    assert!(
        refused > 0,
        "expected remaining pipelined frames to be refused"
    );
    assert_eq!(succeeded, at_takeover.1);

    runtime.shutdown().await;
}

const ALERTING: &str = "<script>ups=0;addEventListener('mousedown',()=>alert('hi'));\
    addEventListener('mouseup',()=>ups++)</script>";

#[tokio::test(flavor = "multi_thread")]
async fn a_dialog_opened_by_a_click_can_be_answered() {
    let Some(chrome) = chrome_binary() else {
        return;
    };
    let site = Site::start(vec![("/", "text/html", ALERTING.into())]).await;
    let mut tab = Tab::open(chrome, &site.url("/")).await;
    let pressed = tab.mouse("mousePressed").await;

    let released = tab.mouse("mouseReleased").await;
    let dialog = tab.client.event("Page.javascriptDialogOpening").await;
    assert_eq!(dialog["message"], "hi");
    tab.ok("Page.handleJavaScriptDialog", json!({ "accept": true }))
        .await;
    tab.client.succeeds(pressed).await;
    tab.client.succeeds(released).await;
    assert_eq!(tab.peek("ups").await, 1);
    tab.runtime.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_takeover_during_a_dialog_refuses_all_that_waits_for_it() {
    let Some(chrome) = chrome_binary() else {
        return;
    };
    let site = Site::start(vec![("/", "text/html", ALERTING.into())]).await;
    let mut tab = Tab::open(chrome, &site.url("/")).await;
    let pressed = tab.mouse("mousePressed").await;
    let mut waiting = Vec::new();
    for _ in 0..3 {
        waiting.push(tab.mouse("mouseReleased").await);
    }
    tab.client.event("Page.javascriptDialogOpening").await;
    tab.runtime.control("s").take_over().await.unwrap();
    let accept = json!({ "accept": true });
    let answered = tab
        .send("Page.handleJavaScriptDialog", accept.clone())
        .await;
    let refused = tab.client.answer(answered).await;
    assert_eq!(refused["error"]["data"], "human_takeover_active");

    let view = tab.runtime.browsers().view("s").unwrap();
    let page = view.active_tab.borrow().clone();
    view.transport
        .call(
            "Page.handleJavaScriptDialog",
            Some(&accept.to_string()),
            page.as_deref(),
            5_000,
        )
        .await
        .unwrap();
    tab.client.succeeds(pressed).await;
    for id in waiting {
        let refused = tab.client.answer(id).await;
        assert_eq!(refused["error"]["data"], "human_takeover_active");
    }
    assert_eq!(tab.peek("ups").await, 0);
    drop(view);
    tab.runtime.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_navigation_the_client_intercepts_can_continue() {
    let Some(chrome) = chrome_binary() else {
        return;
    };
    let site = Site::start(vec![
        ("/", "text/html", "<p>one".into()),
        ("/next", "text/html", "<title>next</title>".into()),
    ])
    .await;
    let mut tab = Tab::open(chrome, &site.url("/")).await;
    tab.ok("Fetch.enable", json!({})).await;
    let next = site.url("/next");
    let navigated = tab.send("Page.navigate", json!({ "url": next })).await;
    let paused = tab.client.event("Fetch.requestPaused").await;
    assert_eq!(paused["request"]["url"], next);
    let request = json!({ "requestId": paused["requestId"] });
    tab.ok("Fetch.continueRequest", request).await;
    let result = tab.client.succeeds(navigated).await;
    assert!(result.get("errorText").is_none(), "{result}");
    tab.client.event("Page.loadEventFired").await;
    assert_eq!(tab.peek("document.title").await, "next");
    tab.runtime.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_navigation_can_be_stopped() {
    let Some(chrome) = chrome_binary() else {
        return;
    };
    let site = Site::start(vec![("/", "text/html", "<title>here</title>".into())]).await;
    let mut tab = Tab::open(chrome, &site.url("/")).await;
    tab.ok("Network.enable", json!({})).await;
    let stalled = json!({ "url": silent_server().await });
    let navigated = tab.send("Page.navigate", stalled).await;
    tab.client.event("Network.requestWillBeSent").await;
    tab.ok("Page.stopLoading", json!({})).await;
    let result = tab.client.succeeds(navigated).await;
    assert_eq!(result["errorText"], "net::ERR_ABORTED");
    assert_eq!(tab.peek("document.title").await, "here");
    tab.runtime.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_breakpoint_hit_by_input_can_be_resumed() {
    let Some(chrome) = chrome_binary() else {
        return;
    };
    let page = "<script>keys=0;addEventListener('keydown',()=>{debugger;keys++})</script>";
    let site = Site::start(vec![("/", "text/html", page.into())]).await;
    let mut tab = Tab::open(chrome, &site.url("/")).await;
    tab.ok("Debugger.enable", json!({})).await;
    let key = json!({ "type": "keyDown", "text": "a", "key": "a", "code": "KeyA" });
    let typed = tab.send("Input.dispatchKeyEvent", key).await;
    tab.client.event("Debugger.paused").await;
    tab.ok("Debugger.resume", json!({})).await;
    tab.client.succeeds(typed).await;
    assert_eq!(tab.peek("keys").await, 1);
    tab.runtime.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stalled_navigation_does_not_block_retry_input_or_takeover() {
    let Some(chrome) = chrome_binary() else {
        return;
    };
    let site = Site::start(vec![
        ("/", "text/html", "<title>first</title>".into()),
        ("/second", "text/html", "<title>second</title>".into()),
    ])
    .await;
    let mut tab = Tab::open(chrome, &site.url("/")).await;
    tab.ok("Network.enable", json!({})).await;

    let stalled = json!({ "url": silent_server().await });
    let _stalled_nav = tab.send("Page.navigate", stalled).await;
    tab.client.event("Network.requestWillBeSent").await;

    let retry = tab
        .ok("Page.navigate", json!({ "url": site.url("/second") }))
        .await;
    assert!(retry["frameId"].is_string(), "{retry}");

    let stalled2 = json!({ "url": silent_server().await });
    let _stalled_nav2 = tab.send("Page.navigate", stalled2).await;
    tab.client.event("Network.requestWillBeSent").await;
    let started = std::time::Instant::now();
    tab.runtime.control("s").take_over().await.unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(300),
        "takeover stalled behind navigation: {:?}",
        started.elapsed()
    );

    tab.runtime.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn navigation_does_not_overtake_pipelined_input_in_the_same_tab() {
    let Some(chrome) = chrome_binary() else {
        return;
    };
    let page = "<script>keys=0;addEventListener('keydown',()=>keys++)</script><title>old</title>";
    let site = Site::start(vec![
        ("/", "text/html", page.into()),
        ("/next", "text/html", page.replace("old", "next")),
    ])
    .await;
    let mut tab = Tab::open(chrome, &site.url("/")).await;

    let mut ids = Vec::new();
    for _ in 0..50 {
        ids.push(
            tab.send(
                "Input.dispatchKeyEvent",
                json!({ "type": "keyDown", "text": "a", "key": "a", "code": "KeyA" }),
            )
            .await,
        );
    }
    let nav = tab
        .send("Page.navigate", json!({ "url": site.url("/next") }))
        .await;
    for id in ids {
        tab.client.succeeds(id).await;
    }
    tab.client.succeeds(nav).await;

    let mut title = String::new();
    for _ in 0..100 {
        if let Some(t) = tab.peek("document.title").await.as_str() {
            title = t.to_owned();
            if title == "next" {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(title, "next");
    assert_eq!(tab.peek("keys").await, 0, "keys leaked onto the new page");
    tab.runtime.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn hung_input_handler_does_not_block_navigate_or_close() {
    let Some(chrome) = chrome_binary() else {
        return;
    };
    let hung =
        "<script>addEventListener('mousedown',()=>{while(true){}})</script><title>hung</title>";
    let site = Site::start(vec![
        ("/", "text/html", hung.into()),
        ("/ok", "text/html", "<title>ok</title>".into()),
    ])
    .await;
    let mut tab = Tab::open(chrome, &site.url("/")).await;

    let _stuck = tab.mouse("mousePressed").await;
    let _queued_up = tab.mouse("mouseReleased").await;
    let nav_id = tab
        .send("Page.navigate", json!({ "url": site.url("/ok") }))
        .await;
    let started = std::time::Instant::now();

    for _ in 0..16 {
        let _ = tab.client.send(None, "Browser.getVersion", json!({})).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let nav = tab.client.succeeds(nav_id).await;
    assert!(nav["frameId"].is_string(), "{nav}");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "navigate hung behind queued input under active traffic: {:?}",
        started.elapsed()
    );
    tab.runtime.shutdown().await;
}
