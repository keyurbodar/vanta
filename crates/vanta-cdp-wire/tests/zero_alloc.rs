#![forbid(unsafe_code)]

use bytes::BytesMut;
use serde_json::value::{RawValue, to_raw_value};
use std::borrow::Cow;
use std::sync::Arc;
use vanta_cdp_wire::{
    CdpEvent, CdpMessage, CdpMux, CdpRequest, CdpResponse, ClientOutcome, EngineOutcome, MuxOutput,
    ReplyOrdering,
};

const CLICK_REQ: &[u8] = br#"{"id":7,"method":"Input.dispatchMouseEvent","params":{"type":"mousePressed","x":412.5,"y":96,"button":"left","clickCount":1},"sessionId":"PAGE"}"#;
const OK_RESP: &[u8] = br#"{"id":7,"result":{"frameId":"F1"},"sessionId":"PAGE"}"#;
const PAGE_EVT: &[u8] =
    br#"{"method":"Page.loadEventFired","params":{"timestamp":1234.5},"sessionId":"PAGE"}"#;

fn empty_object() -> Box<RawValue> {
    to_raw_value(&serde_json::json!({})).expect("serializable")
}

#[test]
fn decode_borrows_without_string_allocations() {
    let Ok(CdpMessage::Request(req)) = CdpMessage::decode(CLICK_REQ) else {
        panic!("expected request");
    };
    assert!(matches!(
        req.method,
        Cow::Borrowed("Input.dispatchMouseEvent")
    ));
    assert!(matches!(req.session_id, Some(Cow::Borrowed("PAGE"))));

    let Ok(CdpMessage::Response(resp)) = CdpMessage::decode(OK_RESP) else {
        panic!("expected response");
    };
    assert!(matches!(resp.session_id, Some(Cow::Borrowed("PAGE"))));

    let Ok(CdpMessage::Event(evt)) = CdpMessage::decode(PAGE_EVT) else {
        panic!("expected event");
    };
    assert!(matches!(evt.method, Cow::Borrowed("Page.loadEventFired")));
    assert!(matches!(evt.session_id, Some(Cow::Borrowed("PAGE"))));
}

#[test]
fn encode_hot_path_zero_reallocations_after_warmup() {
    let Ok(CdpMessage::Request(req)) = CdpMessage::decode(CLICK_REQ) else {
        panic!("expected request");
    };
    let Ok(CdpMessage::Response(resp)) = CdpMessage::decode(OK_RESP) else {
        panic!("expected response");
    };
    let Ok(CdpMessage::Event(evt)) = CdpMessage::decode(PAGE_EVT) else {
        panic!("expected event");
    };

    let mut buf = BytesMut::with_capacity(1024);

    req.encode_request_into(&mut buf);
    buf.clear();
    resp.encode_response_into(&mut buf);
    buf.clear();
    evt.encode_event_into(&mut buf);
    buf.clear();

    let cap = buf.capacity();
    let ptr = buf.as_ptr();

    for _ in 0..10_000 {
        buf.clear();
        req.encode_request_into(&mut buf);
        assert_eq!(&buf[..], CLICK_REQ);
        assert_eq!(buf.capacity(), cap, "request encode reallocated BytesMut");
        assert_eq!(buf.as_ptr(), ptr, "request encode moved BytesMut backing");

        buf.clear();
        resp.encode_response_into(&mut buf);
        assert_eq!(&buf[..], OK_RESP);
        assert_eq!(buf.capacity(), cap, "response encode reallocated BytesMut");
        assert_eq!(buf.as_ptr(), ptr, "response encode moved BytesMut backing");

        buf.clear();
        evt.encode_event_into(&mut buf);
        assert_eq!(&buf[..], PAGE_EVT);
        assert_eq!(buf.capacity(), cap, "event encode reallocated BytesMut");
        assert_eq!(buf.as_ptr(), ptr, "event encode moved BytesMut backing");
    }
}

#[test]
fn mux_round_trip_zero_reallocations_after_warmup() {
    for ordering in [ReplyOrdering::ArrivalOrder, ReplyOrdering::RequestOrder] {
        let mut mux = CdpMux::new(Arc::default());
        let mut out = MuxOutput::new();
        let client = mux.add_client(ordering, &mut out);
        for frame in [
            r#"{"id":1,"result":{"sessionId":"ROOT"}}"#,
            r#"{"method":"Target.attachedToTarget","params":{"sessionId":"PAGE"},"sessionId":"ROOT"}"#,
        ] {
            mux.handle_engine_frame(frame.as_bytes(), &mut out)
                .expect("setup");
        }

        let result = empty_object();
        let mut reply = BytesMut::with_capacity(1024);

        let run_one = |mux: &mut CdpMux, out: &mut MuxOutput, reply: &mut BytesMut| {
            out.clear();
            let outcome = mux
                .handle_client_frame(client, CLICK_REQ, out)
                .expect("forwarded");
            assert_eq!(outcome, ClientOutcome::Forwarded);

            reply.clear();
            for (_, frame) in out.frames() {
                let Ok(CdpMessage::Request(CdpRequest { id, session_id, .. })) =
                    CdpMessage::decode(frame)
                else {
                    panic!("expected forwarded request");
                };
                assert!(matches!(session_id, Some(Cow::Borrowed(_))));
                CdpResponse {
                    id,
                    outcome: Ok(&result),
                    session_id,
                }
                .encode_response_into(reply);
            }

            out.clear();
            let eng_outcome = mux.handle_engine_frame(reply, out).expect("routed");
            assert_eq!(eng_outcome, EngineOutcome::Routed(client));
            assert!(!out.is_empty());
        };

        for _ in 0..8 {
            run_one(&mut mux, &mut out, &mut reply);
        }

        let reply_cap = reply.capacity();
        let reply_ptr = reply.as_ptr();

        for _ in 0..1_000 {
            run_one(&mut mux, &mut out, &mut reply);
            assert_eq!(
                reply.capacity(),
                reply_cap,
                "mux reply BytesMut reallocated"
            );
            assert_eq!(reply.as_ptr(), reply_ptr, "mux reply BytesMut moved");
        }

        let evt = CdpEvent {
            method: Cow::Borrowed("Page.loadEventFired"),
            params: None,
            session_id: Some(Cow::Borrowed("PAGE")),
        };
        reply.clear();
        evt.encode_event_into(&mut reply);
        assert_eq!(reply.capacity(), reply_cap);
        assert_eq!(reply.as_ptr(), reply_ptr);
    }
}
