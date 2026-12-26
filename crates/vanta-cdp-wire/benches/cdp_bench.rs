use bytes::BytesMut;
use divan::{AllocProfiler, Bencher, black_box};
use serde_json::value::{RawValue, to_raw_value};
use std::sync::Arc;
use vanta_cdp_wire::{CdpMessage, CdpMux, CdpRequest, CdpResponse, MuxOutput, ReplyOrdering};

#[global_allocator]
static ALLOC: AllocProfiler = AllocProfiler::system();

const CLICK: &[u8] = br#"{"id":7,"method":"Input.dispatchMouseEvent","params":{"type":"mousePressed","x":412.5,"y":96,"button":"left","clickCount":1},"sessionId":"PAGE"}"#;

fn main() {
    divan::main();
}

fn empty_object() -> Box<RawValue> {
    to_raw_value(&serde_json::json!({})).expect("serializable")
}

#[divan::bench]
fn bench_encode_cdp(bencher: Bencher) {
    let Ok(CdpMessage::Request(request)) = CdpMessage::decode(CLICK) else {
        panic!("CLICK is a request");
    };
    let mut buf = BytesMut::with_capacity(1024);
    bencher.bench_local(|| {
        buf.clear();
        black_box(&request).encode_request_into(&mut buf);
        black_box(buf.len())
    });
}

#[divan::bench]
fn bench_decode_cdp(bencher: Bencher) {
    bencher.bench_local(|| CdpMessage::decode(black_box(CLICK)).is_ok());
}

#[divan::bench(args = [ReplyOrdering::ArrivalOrder, ReplyOrdering::RequestOrder])]
fn bench_mux_round_trip(bencher: Bencher, ordering: ReplyOrdering) {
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
    bencher.bench_local(|| {
        out.clear();
        mux.handle_client_frame(client, black_box(CLICK), &mut out)
            .expect("forwarded");
        reply.clear();
        for (_, frame) in out.frames() {
            if let Ok(CdpMessage::Request(CdpRequest { id, session_id, .. })) =
                CdpMessage::decode(frame)
            {
                CdpResponse {
                    id,
                    outcome: Ok(&result),
                    session_id,
                }
                .encode_response_into(&mut reply);
            }
        }
        out.clear();
        mux.handle_engine_frame(&reply, &mut out).expect("routed");
        black_box(out.is_empty())
    });
}
