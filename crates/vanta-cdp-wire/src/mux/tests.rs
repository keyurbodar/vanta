use super::*;
use serde_json::{Value, json};

struct Rig {
    mux: CdpMux,
    out: MuxOutput,
}

impl Rig {
    fn new() -> Self {
        Self {
            mux: CdpMux::new(Arc::default()),
            out: MuxOutput::new(),
        }
    }

    fn drain(&mut self) -> Vec<(Destination, Value)> {
        let frames = self
            .out
            .frames()
            .map(|(to, frame)| (to, serde_json::from_slice(frame).expect("valid JSON")))
            .collect();
        self.out.clear();
        frames
    }

    fn engine(&mut self, frame: Value) -> EngineOutcome {
        self.mux
            .handle_engine_frame(frame.to_string().as_bytes(), &mut self.out)
            .expect("valid engine frame")
    }

    fn client(&mut self, client: ClientId, frame: Value) -> ClientOutcome {
        self.mux
            .handle_client_frame(client, frame.to_string().as_bytes(), &mut self.out)
            .expect("valid client frame")
    }

    fn forward(&mut self, client: ClientId, frame: Value) -> Value {
        assert_eq!(self.client(client, frame), ClientOutcome::Forwarded);
        let frames = self.drain();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].0, Destination::Engine);
        frames[0].1["id"].clone()
    }

    fn join(&mut self, root: &str, ordering: ReplyOrdering) -> ClientId {
        let client = self.mux.add_client(ordering, &mut self.out);
        let id = self.drain()[0].1["id"].clone();
        let outcome = self.engine(json!({"id": id, "result": {"sessionId": root}}));
        assert_eq!(outcome, EngineOutcome::ClientReady(client));
        client
    }

    fn attach(&mut self, client: ClientId, root: &str, session: &str) {
        let id = self.forward(
            client,
            json!({"id": 900, "method": "Target.attachToTarget",
                   "params": {"targetId": "T", "flatten": true}}),
        );
        self.engine(
            json!({"method": "Target.attachedToTarget", "sessionId": root,
                           "params": {"sessionId": session}}),
        );
        self.engine(json!({"id": id, "sessionId": root, "result": {"sessionId": session}}));
        let to = Destination::Client(client);
        assert_eq!(
            self.drain(),
            [
                (
                    to,
                    json!({"method": "Target.attachedToTarget", "params": {"sessionId": session}})
                ),
                (to, json!({"id": 900, "result": {"sessionId": session}})),
            ]
        );
    }
}

fn error_label(frame: &Value) -> &str {
    frame["error"]["data"].as_str().unwrap_or_default()
}

#[test]
fn identical_client_ids_are_remapped_and_root_sessions_hidden() {
    let mut rig = Rig::new();
    let a = rig.join("rootA", ReplyOrdering::ArrivalOrder);
    let b = rig.join("rootB", ReplyOrdering::ArrivalOrder);
    let request = json!({"id": 1, "method": "Browser.getVersion"});
    rig.client(a, request.clone());
    rig.client(b, request);
    let sent = rig.drain();
    assert_eq!(sent[0].1["sessionId"], "rootA");
    assert_eq!(sent[1].1["sessionId"], "rootB");
    assert_ne!(sent[0].1["id"], sent[1].1["id"]);

    rig.engine(json!({"id": sent[1].1["id"], "sessionId": "rootB", "result": {"to": "b"}}));
    rig.engine(json!({"id": sent[0].1["id"], "sessionId": "rootA", "result": {"to": "a"}}));
    assert_eq!(
        rig.drain(),
        [
            (
                Destination::Client(b),
                json!({"id": 1, "result": {"to": "b"}})
            ),
            (
                Destination::Client(a),
                json!({"id": 1, "result": {"to": "a"}})
            ),
        ]
    );
}

#[test]
fn sessions_and_events_belong_to_one_client() {
    let mut rig = Rig::new();
    let a = rig.join("rootA", ReplyOrdering::ArrivalOrder);
    let b = rig.join("rootB", ReplyOrdering::ArrivalOrder);
    rig.attach(a, "rootA", "pageA");

    let event = json!({"method": "Page.loadEventFired", "params": {}, "sessionId": "pageA"});
    assert_eq!(rig.engine(event.clone()), EngineOutcome::Routed(a));
    assert_eq!(rig.drain(), [(Destination::Client(a), event)]);

    for session in ["pageA", "rootA", "rootB", "nope"] {
        let outcome = rig.client(
            b,
            json!({"id": 5, "method": "Page.reload", "sessionId": session}),
        );
        assert_eq!(outcome, ClientOutcome::Rejected(ErrorCode::NotFound));
        let frames = rig.drain();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].0, Destination::Client(b));
        assert_eq!(frames[0].1["error"]["code"], -32001);
    }
}

#[test]
fn request_order_holds_early_replies_and_local_rejections() {
    let mut rig = Rig::new();
    let a = rig.join("rootA", ReplyOrdering::RequestOrder);
    let first = rig.forward(a, json!({"id": 1, "method": "A.a"}));
    let second = rig.forward(a, json!({"id": 2, "method": "A.b"}));
    rig.mux.control().set(ControlMode::ReadOnlyLocked);
    let outcome = rig.client(a, json!({"id": 3, "method": "Input.insertText"}));
    assert_eq!(
        outcome,
        ClientOutcome::Rejected(ErrorCode::ReadOnlyViolation)
    );
    rig.engine(json!({"id": second, "result": {}}));
    assert!(rig.out.is_empty());
    rig.engine(json!({"id": first, "result": {}}));
    let ids: Vec<_> = rig.drain().into_iter().map(|f| f.1["id"].clone()).collect();
    assert_eq!(ids, [1, 2, 3]);
}

#[test]
fn input_is_gated_by_control_mode() {
    let mut rig = Rig::new();
    let a = rig.join("rootA", ReplyOrdering::ArrivalOrder);
    rig.attach(a, "rootA", "pageA");

    let input = br#"{"id":1,"method":"\u0049nput.dispatchMouseEvent","sessionId":"pageA"}"#;
    for (mode, label) in [
        (ControlMode::HumanControl, "human_takeover_active"),
        (ControlMode::ReadOnlyLocked, "read_only_violation"),
    ] {
        rig.mux.control().set(mode);
        rig.mux
            .handle_client_frame(a, input, &mut rig.out)
            .expect("valid frame");
        let frames = rig.drain();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].0, Destination::Client(a));
        assert_eq!(frames[0].1["sessionId"], "pageA");
        assert_eq!(error_label(&frames[0].1), label);
        rig.forward(a, json!({"id": 2, "method": "Page.captureScreenshot"}));
    }
    rig.mux.control().set(ControlMode::AgentActive);
    rig.forward(a, json!({"id": 3, "method": "Input.insertText"}));
}

#[test]
fn methods_that_escape_flat_routing_are_rejected() {
    let mut rig = Rig::new();
    let a = rig.join("rootA", ReplyOrdering::ArrivalOrder);
    for (method, params, code) in [
        (
            "Target.sendMessageToTarget",
            json!({}),
            ErrorCode::PolicyDenied,
        ),
        (
            "Target.exposeDevToolsProtocol",
            json!({}),
            ErrorCode::PolicyDenied,
        ),
        (
            "Target.attachToTarget",
            json!({"targetId": "T"}),
            ErrorCode::InvalidArgument,
        ),
        (
            "Target.setAutoAttach",
            json!({"autoAttach": true, "flatten": false}),
            ErrorCode::InvalidArgument,
        ),
    ] {
        let outcome = rig.client(a, json!({"id": 1, "method": method, "params": params}));
        assert_eq!(outcome, ClientOutcome::Rejected(code), "{method}");
        assert_eq!(rig.drain()[0].0, Destination::Client(a));
    }
    rig.forward(
        a,
        json!({"id": 1, "method": "Target.setAutoAttach", "params": {"autoAttach": false}}),
    );
}

#[test]
fn crash_fails_calls_then_allows_recovery() {
    let mut rig = Rig::new();
    let a = rig.join("rootA", ReplyOrdering::RequestOrder);
    rig.attach(a, "rootA", "pageA");
    let evaluate = json!({"id": 1, "method": "Runtime.evaluate", "sessionId": "pageA"});
    let late = rig.forward(a, evaluate.clone());
    rig.engine(json!({"method": "Inspector.targetCrashed", "params": {}, "sessionId": "pageA"}));
    let frames = rig.drain();
    assert_eq!(frames.len(), 2);
    assert_eq!(error_label(&frames[0].1), "target_crashed");
    assert_eq!(frames[1].1["method"], "Inspector.targetCrashed");
    assert_eq!(
        rig.engine(json!({"id": late, "result": {}, "sessionId": "pageA"})),
        EngineOutcome::Ignored
    );

    assert_eq!(
        rig.client(a, evaluate.clone()),
        ClientOutcome::Rejected(ErrorCode::TargetCrashed)
    );
    rig.drain();
    rig.forward(
        a,
        json!({"id": 2, "method": "Page.reload", "sessionId": "pageA"}),
    );
    rig.engine(json!({"method": "Inspector.targetReloadedAfterCrash", "sessionId": "pageA"}));
    rig.drain();
    rig.forward(a, evaluate);
}

#[test]
fn detach_closes_descendants_before_reporting() {
    let mut rig = Rig::new();
    let a = rig.join("rootA", ReplyOrdering::ArrivalOrder);
    rig.attach(a, "rootA", "pageA");
    rig.engine(
        json!({"method": "Target.attachedToTarget", "sessionId": "pageA",
                      "params": {"sessionId": "frameA"}}),
    );
    rig.drain();
    rig.forward(
        a,
        json!({"id": 7, "method": "DOM.enable", "sessionId": "frameA"}),
    );
    rig.engine(
        json!({"method": "Target.detachedFromTarget", "sessionId": "rootA",
                      "params": {"sessionId": "pageA"}}),
    );
    let frames = rig.drain();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].1["id"], 7);
    assert_eq!(frames[0].1["sessionId"], "frameA");
    assert_eq!(error_label(&frames[0].1), "not_found");
    assert_eq!(frames[1].1["method"], "Target.detachedFromTarget");
    assert_eq!(rig.mux.sessions.len(), 1);
    assert_eq!(rig.mux.by_wire_id.len(), 1);
    assert!(rig.mux.pending.is_empty());
}

#[test]
fn removed_client_leaves_nothing_behind() {
    let mut rig = Rig::new();
    let a = rig.join("rootA", ReplyOrdering::ArrivalOrder);
    rig.attach(a, "rootA", "pageA");
    let late = rig.forward(a, json!({"id": 1, "method": "A.a", "sessionId": "pageA"}));
    rig.mux.remove_client(a, &mut rig.out);
    let frames = rig.drain();
    assert_eq!(frames[0].1["method"], "Target.detachFromTarget");
    assert_eq!(frames[0].1["params"]["sessionId"], "rootA");
    for frame in [
        json!({"id": late, "result": {}}),
        json!({"method": "Page.x", "sessionId": "pageA"}),
        json!({"id": frames[0].1["id"], "result": {}}),
    ] {
        assert_eq!(rig.engine(frame), EngineOutcome::Ignored);
    }
    assert!(rig.out.is_empty());
    assert!(rig.mux.pending.is_empty() && rig.mux.sessions.is_empty());
    assert!(rig.mux.by_wire_id.is_empty());
}

#[test]
fn client_removed_while_opening_has_its_session_detached() {
    let mut rig = Rig::new();
    let a = rig.mux.add_client(ReplyOrdering::default(), &mut rig.out);
    let id = rig.drain()[0].1["id"].clone();
    let early = rig
        .mux
        .handle_client_frame(a, br#"{"id":1,"method":"A.a"}"#, &mut rig.out);
    assert_eq!(early.expect_err("not ready").code, ErrorCode::NotReady);
    rig.mux.remove_client(a, &mut rig.out);
    rig.engine(json!({"id": id, "result": {"sessionId": "rootA"}}));
    assert_eq!(rig.drain()[0].1["params"]["sessionId"], "rootA");
    assert!(rig.mux.sessions.is_empty());
}

#[test]
fn engine_can_refuse_or_drop_a_client() {
    let mut rig = Rig::new();
    let a = rig.mux.add_client(ReplyOrdering::default(), &mut rig.out);
    let id = rig.drain()[0].1["id"].clone();
    let refused = rig.engine(json!({"id": id, "error": {"code": -32601, "message": "no"}}));
    assert!(
        matches!(refused, EngineOutcome::ClientClosed(c, e) if c == a && e.code == ErrorCode::UnsupportedByEngine)
    );

    let b = rig.join("rootB", ReplyOrdering::RequestOrder);
    rig.forward(b, json!({"id": 1, "method": "A.a"}));
    let dropped = rig
        .engine(json!({"method": "Target.detachedFromTarget", "params": {"sessionId": "rootB"}}));
    assert!(matches!(dropped, EngineOutcome::ClientClosed(c, _) if c == b));
    assert_eq!(rig.drain()[0].1["id"], 1);
    assert!(rig.mux.clients.is_empty());
}

#[test]
fn engine_loss_answers_every_call() {
    let mut rig = Rig::new();
    let a = rig.join("rootA", ReplyOrdering::RequestOrder);
    let b = rig.join("rootB", ReplyOrdering::ArrivalOrder);
    for (client, id) in [(a, 1), (b, 1), (a, 2)] {
        rig.forward(client, json!({"id": id, "method": "A.a"}));
    }
    rig.mux.engine_lost(&mut rig.out);
    let frames = rig.drain();
    assert_eq!(frames.len(), 3);
    assert!(
        frames
            .iter()
            .all(|f| error_label(&f.1) == "transport_failed")
    );
}

#[test]
fn a_session_id_claimed_twice_is_a_protocol_error() {
    let mut rig = Rig::new();
    let a = rig.join("rootA", ReplyOrdering::ArrivalOrder);
    rig.join("rootB", ReplyOrdering::ArrivalOrder);
    rig.attach(a, "rootA", "pageA");
    for method in ["Target.attachedToTarget", "Target.detachedFromTarget"] {
        let frame =
            json!({"method": method, "sessionId": "rootB", "params": {"sessionId": "pageA"}});
        let error = rig
            .mux
            .handle_engine_frame(frame.to_string().as_bytes(), &mut rig.out)
            .expect_err("must not cross clients");
        assert_eq!(error.code, ErrorCode::TransportFailed);
        assert!(rig.out.is_empty());
    }
}

#[test]
fn engine_ids_wrap_within_int32_and_skip_live_calls() {
    let mut rig = Rig::new();
    let a = rig.join("rootA", ReplyOrdering::ArrivalOrder);
    rig.mux.next_engine_id = 1;
    assert_eq!(rig.forward(a, json!({"id": 1, "method": "A.a"})), 1);
    rig.mux.next_engine_id = MAX_ENGINE_ID;
    assert_eq!(
        rig.forward(a, json!({"id": 2, "method": "A.a"})),
        MAX_ENGINE_ID
    );
    assert_eq!(rig.forward(a, json!({"id": 3, "method": "A.a"})), 2);
}

#[test]
fn rejection_labels_match_shared_error_codes() {
    for rejection in [
        READ_ONLY,
        HUMAN_ACTIVE,
        NOT_FLAT,
        TUNNEL,
        SESSION_NOT_FOUND,
        SESSION_DETACHED,
        TARGET_CRASHED,
        ENGINE_LOST,
    ] {
        assert_eq!(json!(rejection.code), rejection.label);
    }
}
