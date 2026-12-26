use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{accept_async, connect_async};
use vanta_axtree::{Locator, SnapshotOptions};
use vanta_cdp_io::{
    AxTreeDriver, CdpClient, CdpEventFrame, CdpMuxBridge, CdpTransport, FrameMetadata,
    ScreencastHub, ScreencastParams, ViewerAction,
};
use vanta_cdp_wire::{ClientOutcome, ControlLock, ReplyOrdering};
use vanta_proto::{ControlMode, ErrorCode, VantaError};

#[tokio::test]
async fn cdp_client_loopback_call_out_of_order_events_timeout_and_close() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept tcp");
        let ws = accept_async(stream).await.expect("accept ws");
        let (mut sink, mut read) = ws.split();

        let mut held_slow: Option<i64> = None;

        while let Some(Ok(msg)) = read.next().await {
            let Message::Text(text) = msg else {
                if matches!(msg, Message::Close(_)) {
                    break;
                }
                continue;
            };
            let req: Value = serde_json::from_str(&text).expect("valid cdp request");
            let id = req["id"].as_i64().expect("id");
            let method = req["method"].as_str().expect("method");

            match method {
                "Browser.getVersion" => {
                    let reply = json!({
                        "id": id,
                        "result": { "product": "Vanta/1.0", "protocolVersion": "1.3" }
                    });
                    sink.send(Message::Text(reply.to_string().into()))
                        .await
                        .expect("send reply");
                }
                "Test.slow" => {
                    held_slow = Some(id);
                }
                "Test.fast" => {
                    let fast_reply = json!({ "id": id, "result": { "order": "fast" } });
                    sink.send(Message::Text(fast_reply.to_string().into()))
                        .await
                        .expect("send fast");

                    if let Some(slow_id) = held_slow.take() {
                        let slow_reply = json!({ "id": slow_id, "result": { "order": "slow" } });
                        sink.send(Message::Text(slow_reply.to_string().into()))
                            .await
                            .expect("send slow");
                    }
                }
                "Test.emitEvent" => {
                    let evt = json!({
                        "method": "Page.loadEventFired",
                        "params": { "timestamp": 42.5 },
                        "sessionId": req.get("sessionId").and_then(Value::as_str).unwrap_or("S1")
                    });
                    sink.send(Message::Text(evt.to_string().into()))
                        .await
                        .expect("send event");
                    let reply = json!({ "id": id, "result": {} });
                    sink.send(Message::Text(reply.to_string().into()))
                        .await
                        .expect("send ok");
                }
                "Test.error" => {
                    let reply = json!({
                        "id": id,
                        "error": {
                            "code": -32000,
                            "message": "Session is locked read-only",
                            "data": "read_only_violation"
                        }
                    });
                    sink.send(Message::Text(reply.to_string().into()))
                        .await
                        .expect("send error");
                }
                "Test.hang" => {}
                _ => {}
            }
        }
    });

    let url = format!("ws://{addr}/devtools/browser/test");
    let client = CdpClient::connect(&url).await.expect("connect cdp client");

    let version = client
        .call("Browser.getVersion", None, None, 2_000)
        .await
        .expect("getVersion");
    let v: Value = serde_json::from_str(&version).expect("json");
    assert_eq!(v["product"], "Vanta/1.0");

    let c1 = client.clone();
    let c2 = client.clone();
    let slow_task = tokio::spawn(async move { c1.call("Test.slow", None, None, 2_000).await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    let fast_res = c2
        .call("Test.fast", None, None, 2_000)
        .await
        .expect("fast call");
    let slow_res = slow_task
        .await
        .expect("join slow")
        .expect("slow call resolved");
    assert_eq!(
        serde_json::from_str::<Value>(&fast_res).unwrap()["order"],
        "fast"
    );
    assert_eq!(
        serde_json::from_str::<Value>(&slow_res).unwrap()["order"],
        "slow"
    );

    let mut events = client.subscribe_events();
    client
        .call("Test.emitEvent", Some("{}"), Some("S-99"), 2_000)
        .await
        .expect("emitEvent");
    let evt = tokio::time::timeout(Duration::from_secs(2), events.recv())
        .await
        .expect("event timeout")
        .expect("event recv");
    assert_eq!(evt.method, "Page.loadEventFired");
    assert_eq!(evt.session_id.as_deref(), Some("S-99"));
    assert!(evt.params.as_deref().unwrap().contains("42.5"));

    let err = client
        .call("Test.error", None, None, 2_000)
        .await
        .expect_err("expected error");
    assert_eq!(err.code, ErrorCode::ReadOnlyViolation);

    let timeout_err = client
        .call("Test.hang", None, None, 80)
        .await
        .expect_err("expected timeout");
    assert_eq!(timeout_err.code, ErrorCode::Timeout);

    client.close().await.expect("close");
    assert!(client.is_closed());
    let after_close = client
        .call("Browser.getVersion", None, None, 500)
        .await
        .expect_err("closed client must fail");
    assert_eq!(after_close.code, ErrorCode::TransportFailed);

    server.await.expect("server join");
}

#[tokio::test]
async fn cdp_client_fails_inflight_calls_on_server_disconnect() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept tcp");
        let mut ws = accept_async(stream).await.expect("accept ws");

        let _ = ws.next().await;
        let _ = ws.close(None).await;
    });

    let client = CdpClient::connect(&format!("ws://{addr}"))
        .await
        .expect("connect");
    let err = client
        .call(
            "Page.navigate",
            Some(r#"{"url":"https://example.com"}"#),
            None,
            2_000,
        )
        .await
        .expect_err("must fail on disconnect");
    assert_eq!(err.code, ErrorCode::TransportFailed);
}

#[tokio::test]
async fn cdp_mux_bridge_multiplexes_and_enforces_control_lock() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept tcp");
        let ws = accept_async(stream).await.expect("accept ws");
        let (mut sink, mut read) = ws.split();
        let mut root_counter = 0u32;

        while let Some(Ok(msg)) = read.next().await {
            let Message::Text(text) = msg else {
                if matches!(msg, Message::Close(_)) {
                    break;
                }
                continue;
            };
            let req: Value = serde_json::from_str(&text).expect("valid cdp json");
            let id = req["id"].as_i64().expect("id");
            let method = req["method"].as_str().expect("method");
            let session_id = req.get("sessionId").and_then(Value::as_str);

            let reply = if method == "Target.attachToBrowserTarget" {
                root_counter += 1;
                json!({ "id": id, "result": { "sessionId": format!("root-{root_counter}") } })
            } else {
                let mut obj = json!({
                    "id": id,
                    "result": { "echoedMethod": method }
                });
                if let Some(sid) = session_id {
                    obj["sessionId"] = json!(sid);
                }
                obj
            };
            if sink
                .send(Message::Text(reply.to_string().into()))
                .await
                .is_err()
            {
                break;
            }
        }
    });

    let control = Arc::new(ControlLock::new(ControlMode::AgentActive));
    let bridge = CdpMuxBridge::connect(&format!("ws://{addr}"), Arc::clone(&control))
        .await
        .expect("connect mux bridge");

    let mut client_a = bridge
        .attach_client(ReplyOrdering::ArrivalOrder)
        .await
        .expect("attach client_a");
    let mut client_b = bridge
        .attach_client(ReplyOrdering::ArrivalOrder)
        .await
        .expect("attach client_b");

    let outcome = client_a
        .send_frame(r#"{"id":10,"method":"Input.dispatchMouseEvent","params":{"type":"mousePressed","x":1,"y":2}}"#)
        .await
        .expect("send frame");
    assert_eq!(outcome, ClientOutcome::Forwarded);
    let reply_a = client_a.recv_frame().await.expect("reply a");
    let reply_a_json: Value = serde_json::from_slice(&reply_a).expect("json");
    assert_eq!(reply_a_json["id"], 10);
    assert_eq!(
        reply_a_json["result"]["echoedMethod"],
        "Input.dispatchMouseEvent"
    );

    control.set(ControlMode::ReadOnlyLocked);
    let rejected = client_b
        .send_frame(r#"{"id":20,"method":"Input.dispatchMouseEvent","params":{"type":"mousePressed","x":5,"y":6}}"#)
        .await
        .expect("send frame");
    assert_eq!(
        rejected,
        ClientOutcome::Rejected(ErrorCode::ReadOnlyViolation)
    );
    let err_b = client_b.recv_frame().await.expect("error reply b");
    let err_b_json: Value = serde_json::from_slice(&err_b).expect("json");
    assert_eq!(err_b_json["id"], 20);
    assert_eq!(err_b_json["error"]["data"], "read_only_violation");

    client_a.detach().await;
    client_b.detach().await;
    bridge.close().await.expect("close bridge");
    server.await.expect("server join");
}

#[tokio::test]
async fn slow_mux_client_is_disconnected_instead_of_losing_replies() {
    const FLOOD: usize = 400;

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let (detached_tx, mut detached_rx) = tokio::sync::mpsc::unbounded_channel::<String>();

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept tcp");
        let ws = accept_async(stream).await.expect("accept ws");
        let (mut sink, mut read) = ws.split();
        let mut root_counter = 0u32;

        while let Some(Ok(msg)) = read.next().await {
            let Message::Text(text) = msg else { continue };
            let req: Value = serde_json::from_str(&text).expect("valid cdp json");
            let id = req["id"].as_i64().expect("id");
            let mut result = json!({});
            match req["method"].as_str().expect("method") {
                "Target.attachToBrowserTarget" => {
                    root_counter += 1;
                    result = json!({ "sessionId": format!("root-{root_counter}") });
                }
                "Target.detachFromTarget" => {
                    let sid = req["params"]["sessionId"].as_str().expect("detach sid");
                    let _ = detached_tx.send(sid.to_owned());
                }
                "Test.flood" => {
                    for n in 0..FLOOD {
                        let event = json!({
                            "method": "Test.event",
                            "params": { "n": n },
                            "sessionId": req["sessionId"],
                        });
                        sink.send(Message::Text(event.to_string().into()))
                            .await
                            .expect("send event");
                    }
                }
                _ => {}
            }
            let mut reply = json!({ "id": id, "result": result });
            if let Some(sid) = req.get("sessionId") {
                reply["sessionId"] = sid.clone();
            }
            sink.send(Message::Text(reply.to_string().into()))
                .await
                .expect("send reply");
        }
    });

    let control = Arc::new(ControlLock::new(ControlMode::AgentActive));
    let bridge = CdpMuxBridge::connect(&format!("ws://{addr}"), control)
        .await
        .expect("connect mux bridge");
    let mut slow = bridge
        .attach_client(ReplyOrdering::ArrivalOrder)
        .await
        .expect("attach slow client");
    let mut healthy = bridge
        .attach_client(ReplyOrdering::ArrivalOrder)
        .await
        .expect("attach healthy client");

    slow.send_frame(r#"{"id":1,"method":"Test.flood"}"#)
        .await
        .expect("send flood");
    let detached = tokio::time::timeout(Duration::from_secs(5), detached_rx.recv())
        .await
        .expect("the slow client's engine session must be detached")
        .expect("engine alive");
    assert_eq!(detached, "root-1");

    let mut received = 0usize;
    while let Some(frame) = tokio::time::timeout(Duration::from_secs(5), slow.recv_frame())
        .await
        .expect("the slow client's stream must end")
    {
        let frame: Value = serde_json::from_slice(&frame).expect("json");
        assert_eq!(frame["params"]["n"], received);
        received += 1;
    }
    assert!(received > 0 && received < FLOOD, "received {received}");
    let err = slow
        .send_frame(r#"{"id":2,"method":"Page.enable"}"#)
        .await
        .expect_err("a disconnected client cannot send");
    assert_eq!(err.code, ErrorCode::NotFound);

    healthy
        .send_frame(r#"{"id":3,"method":"Page.enable"}"#)
        .await
        .expect("healthy client still routes");
    let reply = tokio::time::timeout(Duration::from_secs(5), healthy.recv_frame())
        .await
        .expect("healthy reply in time")
        .expect("healthy reply");
    let reply: Value = serde_json::from_slice(&reply).expect("json");
    assert_eq!(reply["id"], 3);

    bridge.close().await.expect("close bridge");
}

type RecordedCall = (String, Option<String>, Option<String>);

struct MockTransport {
    responses: Mutex<VecDeque<Result<String, VantaError>>>,
    calls: Mutex<Vec<RecordedCall>>,
    events_tx: broadcast::Sender<CdpEventFrame>,
}

impl MockTransport {
    fn new(responses: Vec<Result<String, VantaError>>) -> Self {
        let (events_tx, _) = broadcast::channel(16);
        Self {
            responses: Mutex::new(responses.into()),
            calls: Mutex::new(Vec::new()),
            events_tx,
        }
    }

    fn push_response(&self, resp: Result<String, VantaError>) {
        self.responses.lock().push_back(resp);
    }

    fn recorded_calls(&self) -> Vec<RecordedCall> {
        self.calls.lock().clone()
    }
}

impl CdpTransport for MockTransport {
    fn call<'a>(
        &'a self,
        method: &'a str,
        params_json: Option<&'a str>,
        session_id: Option<&'a str>,
        _timeout_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<String, VantaError>> + Send + 'a>> {
        self.calls.lock().push((
            method.to_owned(),
            params_json.map(str::to_owned),
            session_id.map(str::to_owned),
        ));
        let next = self
            .responses
            .lock()
            .pop_front()
            .unwrap_or_else(|| Ok("{}".to_string()));
        Box::pin(async move { next })
    }

    fn subscribe_events(&self) -> broadcast::Receiver<CdpEventFrame> {
        self.events_tx.subscribe()
    }

    fn close<'a>(&'a self) -> Pin<Box<dyn Future<Output = Result<(), VantaError>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
}

fn sample_axtree_v1() -> String {
    json!({
        "nodes": [
            {
                "nodeId": "1",
                "role": { "value": "RootWebArea" },
                "name": { "value": "Login" },
                "childIds": ["2", "3", "4"]
            },
            {
                "nodeId": "2",
                "backendDOMNodeId": 101,
                "role": { "value": "button" },
                "name": { "value": "Sign In" },
                "bounds": { "x": 100.0, "y": 200.0, "width": 80.0, "height": 40.0 }
            },
            {
                "nodeId": "3",
                "backendDOMNodeId": 102,
                "role": { "value": "textbox" },
                "name": { "value": "Email" },
                "bounds": { "x": 100.0, "y": 120.0, "width": 200.0, "height": 30.0 }
            },
            {
                "nodeId": "4",
                "backendDOMNodeId": 103,
                "role": { "value": "button" },
                "name": { "value": "Disabled Action" },
                "bounds": { "x": 100.0, "y": 260.0, "width": 80.0, "height": 40.0 },
                "properties": [
                    { "name": "disabled", "value": { "value": true } }
                ]
            }
        ]
    })
    .to_string()
}

fn sample_axtree_v2() -> String {
    json!({
        "nodes": [
            {
                "nodeId": "1",
                "role": { "value": "RootWebArea" },
                "name": { "value": "Login" },
                "childIds": ["2", "3", "5"]
            },
            {
                "nodeId": "2",
                "backendDOMNodeId": 101,
                "role": { "value": "button" },
                "name": { "value": "Sign In" },
                "bounds": { "x": 100.0, "y": 200.0, "width": 80.0, "height": 40.0 }
            },
            {
                "nodeId": "3",
                "backendDOMNodeId": 102,
                "role": { "value": "textbox" },
                "name": { "value": "Email" },
                "value": { "value": "alice@example.com" },
                "bounds": { "x": 100.0, "y": 120.0, "width": 200.0, "height": 30.0 }
            },
            {
                "nodeId": "5",
                "backendDOMNodeId": 105,
                "role": { "value": "link" },
                "name": { "value": "Forgot password?" },
                "bounds": { "x": 100.0, "y": 300.0, "width": 120.0, "height": 20.0 }
            }
        ]
    })
    .to_string()
}

#[tokio::test]
async fn axtree_driver_snapshot_delta_diff_and_click_e1() {
    let mock = Arc::new(MockTransport::new(vec![
        Ok(sample_axtree_v1()),
        Ok(sample_axtree_v2()),
    ]));
    let driver = AxTreeDriver::new(Arc::clone(&mock));

    let opts = SnapshotOptions {
        interactive_only: true,
        compact: true,
        ..SnapshotOptions::default()
    };

    let snap1 = driver
        .snapshot(Some("sess-1"), &opts)
        .await
        .expect("snap 1");
    assert!(snap1.diff.is_none());
    assert!(snap1.text.contains("button \"Sign In\" [ref=@e1]"));
    assert!(snap1.text.contains("textbox \"Email\" [ref=@e2]"));
    assert_eq!(snap1.ref_count, 3);

    let snap2 = driver
        .snapshot(Some("sess-1"), &opts)
        .await
        .expect("snap 2");
    let diff = snap2.diff.expect("delta diff present");
    assert!(diff.changed);
    assert!(diff.unified_diff.contains("+"));
    assert!(diff.unified_diff.contains("Forgot password?"));

    let e1 = Locator::parse("@e1").expect("parse @e1");
    let click = driver.click(Some("sess-1"), &e1).await.expect("click @e1");
    assert_eq!(click.x, 140.0);
    assert_eq!(click.y, 220.0);
    assert_eq!(click.target.name, "Sign In");

    let calls = mock.recorded_calls();
    assert_eq!(calls.len(), 5);
    assert_eq!(calls[0].0, "Accessibility.getFullAXTree");
    assert_eq!(calls[1].0, "Accessibility.getFullAXTree");
    assert_eq!(calls[2].0, "Input.dispatchMouseEvent");
    assert_eq!(calls[3].0, "Input.dispatchMouseEvent");
    assert_eq!(calls[4].0, "Input.dispatchMouseEvent");
    assert!(calls[3].1.as_deref().unwrap().contains("\"mousePressed\""));
    assert!(calls[3].1.as_deref().unwrap().contains("140"));
    assert!(calls[3].1.as_deref().unwrap().contains("220"));

    let e2 = Locator::parse("@e2").expect("parse @e2");
    driver
        .fill(Some("sess-1"), &e2, "hi")
        .await
        .expect("fill @e2");
    let calls = mock.recorded_calls();
    assert_eq!(calls[5].0, "DOM.focus");
    assert!(calls[5].1.as_deref().unwrap().contains("102"));
    assert_eq!(calls[6].0, "Input.dispatchKeyEvent");
    assert_eq!(calls[7].0, "Input.dispatchKeyEvent");
    assert_eq!(calls[8].0, "Input.dispatchKeyEvent");
    assert_eq!(calls[9].0, "Input.dispatchKeyEvent");
}

#[tokio::test]
async fn axtree_driver_rejects_disabled_element_and_fetches_box_model_when_bounds_missing() {
    let tree_missing_bounds = json!({
        "nodes": [
            {
                "nodeId": "1",
                "role": { "value": "RootWebArea" },
                "childIds": ["2", "3"]
            },
            {
                "nodeId": "2",
                "backendDOMNodeId": 201,
                "role": { "value": "button" },
                "name": { "value": "Lazy Bounds" }
            },
            {
                "nodeId": "3",
                "backendDOMNodeId": 202,
                "role": { "value": "button" },
                "name": { "value": "Locked" },
                "bounds": { "x": 10.0, "y": 10.0, "width": 50.0, "height": 20.0 },
                "properties": [
                    { "name": "disabled", "value": { "value": true } }
                ]
            }
        ]
    })
    .to_string();

    let box_model_resp = json!({
        "model": {
            "border": [10.0, 20.0, 110.0, 20.0, 110.0, 60.0, 10.0, 60.0]
        }
    })
    .to_string();

    let mock = Arc::new(MockTransport::new(vec![
        Ok(tree_missing_bounds),
        Ok(box_model_resp),
    ]));
    let driver = AxTreeDriver::new(Arc::clone(&mock));
    let opts = SnapshotOptions {
        interactive_only: true,
        ..SnapshotOptions::default()
    };
    driver.snapshot(None, &opts).await.expect("snapshot");

    let disabled_err = driver
        .click(None, &Locator::parse("@e2").unwrap())
        .await
        .expect_err("disabled element must fail");
    assert_eq!(disabled_err.code, ErrorCode::NotReady);
    assert_eq!(disabled_err.detail.as_deref(), Some("disabled"));

    mock.push_response(Ok("{}".into()));
    mock.push_response(Ok("{}".into()));
    mock.push_response(Ok("{}".into()));
    let click = driver
        .click(None, &Locator::parse("@e1").unwrap())
        .await
        .expect("click with fetched box model");
    assert_eq!(click.x, 60.0);
    assert_eq!(click.y, 40.0);
}

#[tokio::test]
async fn screencast_hub_zero_fps_unwatched_and_cdp_capture_sync() {
    let control = Arc::new(ControlLock::new(ControlMode::AgentActive));
    let hub = ScreencastHub::new(control);
    let mut watch = hub.subscribe_capture_state();
    let mock = MockTransport::new(vec![]);
    let params = ScreencastParams::default();
    let mut capturing = false;

    assert_eq!(hub.viewer_count(), 0);
    assert!(!hub.should_capture());
    assert!(!*watch.borrow());
    assert_eq!(
        hub.publish_frame("AAAA".into(), FrameMetadata::new(1280, 720)),
        0
    );
    assert_eq!(hub.stats().frames_ignored_unwatched, 1);

    hub.sync_cdp_capture(&mock, None, &params, &mut capturing, 1_000)
        .await
        .expect("sync off");
    assert!(!capturing);
    assert!(mock.recorded_calls().is_empty());

    let viewer = hub.register_viewer(false);
    assert_eq!(hub.viewer_count(), 1);
    assert!(hub.should_capture());
    watch.changed().await.expect("watch true");
    assert!(*watch.borrow());

    hub.sync_cdp_capture(&mock, Some("S1"), &params, &mut capturing, 1_000)
        .await
        .expect("sync start");
    assert!(capturing);
    assert_eq!(mock.recorded_calls()[0].0, "Page.startScreencast");

    drop(viewer);
    assert_eq!(hub.viewer_count(), 0);
    assert!(!hub.should_capture());
    watch.changed().await.expect("watch false");
    assert!(!*watch.borrow());

    hub.sync_cdp_capture(&mock, Some("S1"), &params, &mut capturing, 1_000)
        .await
        .expect("sync stop");
    assert!(!capturing);
    assert_eq!(mock.recorded_calls()[1].0, "Page.stopScreencast");
}

#[tokio::test]
async fn screencast_hub_ack_paced_latest_first_drops_under_backpressure() {
    let control = Arc::new(ControlLock::new(ControlMode::AgentActive));
    let hub = ScreencastHub::new(control);
    let viewer = hub.register_viewer(false);

    let s1 = hub.publish_frame("f1".into(), FrameMetadata::new(1280, 720));
    assert_eq!(s1, 1);
    let f1 = viewer.try_pop_frame().expect("frame 1 delivered");
    assert_eq!(f1.seq, 1);
    assert_eq!(f1.data, "f1");

    assert_eq!(
        hub.publish_frame("f2".into(), FrameMetadata::new(1280, 720)),
        2
    );
    assert_eq!(
        hub.publish_frame("f3".into(), FrameMetadata::new(1280, 720)),
        3
    );
    assert_eq!(
        hub.publish_frame("f4".into(), FrameMetadata::new(1280, 720)),
        4
    );
    assert_eq!(
        hub.publish_frame("f5".into(), FrameMetadata::new(1280, 720)),
        5
    );

    assert!(viewer.try_pop_frame().is_none());
    assert_eq!(hub.stats().frames_dropped_backpressure, 3);

    let action = viewer
        .handle_message(r#"{"type":"ack","seq":1}"#)
        .expect("ack 1");
    assert_eq!(action, ViewerAction::Acked { seq: 1 });

    let f5 = viewer.try_pop_frame().expect("frame 5 delivered");
    assert_eq!(f5.seq, 5);
    assert_eq!(f5.data, "f5");

    assert!(viewer.ack(5));
    assert!(viewer.try_pop_frame().is_none());
}

#[tokio::test]
async fn screencast_hub_enforces_readonly_and_control_lock() {
    let control = Arc::new(ControlLock::new(ControlMode::AgentActive));
    let hub = ScreencastHub::new(Arc::clone(&control));

    let ro_viewer = hub.register_viewer(true);
    let rw_viewer = hub.register_viewer(false);

    let mouse_msg = r#"{"type":"input_mouse","eventType":"mousePressed","x":50,"y":60,"button":"left","clickCount":1,"modifiers":0}"#;
    let key_msg = r#"{"type":"input_keyboard","eventType":"keyDown","key":"a","code":"KeyA","text":"a","modifiers":0}"#;

    let err_mouse = ro_viewer
        .handle_message(mouse_msg)
        .expect_err("ro viewer mouse rejected");
    assert_eq!(err_mouse.code, ErrorCode::ReadOnlyViolation);
    let err_key = ro_viewer
        .handle_message(key_msg)
        .expect_err("ro viewer key rejected");
    assert_eq!(err_key.code, ErrorCode::ReadOnlyViolation);
    assert_eq!(control.mode(), ControlMode::AgentActive);

    let action = rw_viewer
        .handle_message(mouse_msg)
        .expect("rw viewer mouse allowed");
    match action {
        ViewerAction::DispatchCdp {
            method,
            params_json,
        } => {
            assert_eq!(method, "Input.dispatchMouseEvent");
            let v: Value = serde_json::from_str(&params_json).expect("json");
            assert_eq!(v["type"], "mousePressed");
            assert_eq!(v["x"], 50.0);
            assert_eq!(v["y"], 60.0);
        }
        other => panic!("unexpected action: {other:?}"),
    }
    assert_eq!(control.mode(), ControlMode::HumanControl);

    control.set(ControlMode::ReadOnlyLocked);
    let err_locked = rw_viewer
        .handle_message(key_msg)
        .expect_err("global read-only lock must reject");
    assert_eq!(err_locked.code, ErrorCode::ReadOnlyViolation);
    assert_eq!(hub.stats().rejected_readonly_inputs, 3);
}

#[tokio::test]
async fn screencast_hub_loopback_ws_viewer_roundtrip() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");

    let control = Arc::new(ControlLock::new(ControlMode::AgentActive));
    let hub = ScreencastHub::new(control);
    let server_hub = hub.clone();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept tcp");
        let ws = accept_async(stream).await.expect("accept ws");
        server_hub
            .serve_viewer_ws(ws, true, None)
            .await
            .expect("serve viewer");
    });

    let (mut client_ws, _) = connect_async(format!("ws://{addr}"))
        .await
        .expect("connect viewer ws");

    tokio::time::timeout(Duration::from_secs(2), async {
        while hub.viewer_count() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("viewer registered");

    hub.publish_frame("BASE64_1".into(), FrameMetadata::new(800, 600));
    let msg1 = client_ws.next().await.expect("frame 1").expect("ws ok");
    let v1: Value = serde_json::from_str(msg1.to_text().unwrap()).expect("json");
    assert_eq!(v1["type"], "frame");
    assert_eq!(v1["seq"], 1);
    assert_eq!(v1["data"], "BASE64_1");
    assert_eq!(v1["metadata"]["deviceWidth"], 800);

    client_ws
        .send(Message::Text(
            r#"{"type":"input_mouse","eventType":"mousePressed","x":10,"y":20,"button":"left"}"#
                .into(),
        ))
        .await
        .expect("send input");
    let err_msg = client_ws.next().await.expect("err msg").expect("ws ok");
    let err_v: Value = serde_json::from_str(err_msg.to_text().unwrap()).expect("json");
    assert_eq!(err_v["type"], "error");
    assert_eq!(err_v["code"], "read_only_violation");

    hub.publish_frame("BASE64_2".into(), FrameMetadata::new(800, 600));
    hub.publish_frame("BASE64_3".into(), FrameMetadata::new(800, 600));
    client_ws
        .send(Message::Text(r#"{"type":"ack","seq":1}"#.into()))
        .await
        .expect("send ack");

    let msg3 = client_ws.next().await.expect("frame 3").expect("ws ok");
    let v3: Value = serde_json::from_str(msg3.to_text().unwrap()).expect("json");
    assert_eq!(v3["seq"], 3);
    assert_eq!(v3["data"], "BASE64_3");
    assert_eq!(hub.stats().frames_dropped_backpressure, 1);

    let _ = client_ws.close(None).await;
    server.await.expect("server join");
    assert_eq!(hub.viewer_count(), 0);
    assert!(!hub.should_capture());
}
