use bytes::{BufMut, Bytes, BytesMut};
use proptest::prelude::*;
use vanta_mesh::*;
use vanta_proto::*;
use vanta_vault::VaultKey;

fn heartbeat() -> NodeHeartbeat {
    NodeHeartbeat {
        node_id: "n1".into(),
        seq: 7,
        sent_at_ms: 1,
        health: NodeHealth::Healthy,
        free_ram_mb: 512,
        active_sessions: 2,
        warm_chrome_slots: 3,
    }
}

fn node() -> NodeInfo {
    NodeInfo {
        id: "n1".into(),
        name: "eu-1".into(),
        zone: "eu".into(),
        endpoint: "10.0.0.1:7443".into(),
        health: NodeHealth::Healthy,
        engines: vec![EngineKind::Chrome],
        supports_headful: true,
        warm_chrome_slots: 1,
        total_ram_mb: 1,
        free_ram_mb: 1,
        cpu_cores: 1,
        active_sessions: 0,
        tags: vec![],
        last_heartbeat_ms: 0,
    }
}

fn meta() -> ProfileDeltaMeta {
    ProfileDeltaMeta {
        profile_id: "work".into(),
        base_version: 4,
        version: 5,
        fencing_token: 9,
        chunk_index: 0,
        chunk_count: 2,
    }
}

fn chunk() -> ProfileDeltaChunk {
    let key = VaultKey::from_bytes([7; 32]);
    ProfileDeltaChunk::seal(&key, meta(), b"delta").unwrap()
}

fn all_frames() -> Vec<MeshFrame> {
    let requests = [
        MeshRequest::ExecCommand(CommandRequest {
            session_id: Some("s".into()),
            command: "goto".into(),
            args_json: "{}".into(),
            timeout_ms: 5,
        }),
        MeshRequest::RegisterNode(node()),
        MeshRequest::Heartbeat(heartbeat()),
        MeshRequest::PushProfileDelta(chunk()),
        MeshRequest::PullProfileDelta(ProfileDeltaPull {
            profile_id: "work".into(),
            since_version: 4,
            chunk_index: 1,
        }),
        MeshRequest::CreateSession(CreateSessionMeshRequest {
            session_id: "s".into(),
            config: SessionConfig::default(),
            fencing_token: 3,
        }),
        MeshRequest::CloseSession(CloseSessionMeshRequest {
            session_id: "s".into(),
            fencing_token: 3,
        }),
    ];
    let responses = [
        MeshResponse::ExecCommand(CommandResponse::ok("1", 2)),
        MeshResponse::RegisterNode(NodeRegistered {
            node_id: "n1".into(),
            heartbeat_interval_ms: 1000,
        }),
        MeshResponse::Heartbeat(HeartbeatAck { seq: 7 }),
        MeshResponse::PushProfileDelta(ProfileDeltaAck {
            profile_id: "work".into(),
            version: 5,
            chunk_index: 0,
        }),
        MeshResponse::PullProfileDelta(chunk()),
        MeshResponse::SessionCreated {
            session_id: "s".into(),
            ready: true,
        },
        MeshResponse::SessionClosed {
            session_id: "s".into(),
        },
        MeshResponse::Error(VantaError::new(ErrorCode::NotFound, "nope")),
    ];
    let datagrams = [
        MeshDatagram::Heartbeat(heartbeat()),
        MeshDatagram::Screencast(ScreencastFragment {
            session_id: "sess".into(),
            seq: 1,
            timestamp_ms: 2,
            keyframe: true,
            index: 0,
            count: 1,
            data: Bytes::from_static(b"jpeg"),
        }),
    ];
    let mut frames: Vec<_> = requests.into_iter().map(MeshFrame::Request).collect();
    frames.extend(responses.into_iter().map(MeshFrame::Response));
    frames.extend(datagrams.into_iter().map(MeshFrame::Datagram));
    frames
}

#[test]
fn every_frame_round_trips_and_every_truncation_is_an_error() {
    for frame in all_frames() {
        let bytes = frame.encode().unwrap();
        let len = u32::from_be_bytes(bytes[..4].try_into().unwrap());
        assert_eq!(len as usize, bytes.len() - 4);
        assert_eq!(MeshFrame::decode(bytes.clone()).unwrap(), frame);
        for cut in 0..bytes.len() {
            assert!(matches!(
                MeshFrame::decode(bytes.slice(..cut)),
                Err(FrameError::Truncated { .. })
            ));
        }

        for cut in 5..bytes.len() {
            let mut inner = BytesMut::new();
            inner.put_u32(cut as u32 - 4);
            inner.put_slice(&bytes[4..cut]);
            assert_ne!(MeshFrame::decode(inner.freeze()).ok(), Some(frame.clone()));
        }
        let mut trailing = BytesMut::from(&bytes[..]);
        trailing.put_u8(0);
        assert_eq!(
            MeshFrame::decode(trailing.freeze()),
            Err(FrameError::TrailingBytes(1))
        );
    }
}

#[test]
fn oversized_and_invalid_prefixes_are_rejected() {
    let limit = MAX_MESH_FRAME_BYTES as u32;
    for len in [limit + 1, u32::MAX] {
        let error = MeshFrame::decode(Bytes::copy_from_slice(&len.to_be_bytes())).unwrap_err();
        assert_eq!(error, FrameError::Oversized(len as usize));
        assert_eq!(VantaError::from(error).code, ErrorCode::LimitExceeded);
    }
    assert!(matches!(
        MeshFrame::decode(Bytes::copy_from_slice(&limit.to_be_bytes())),
        Err(FrameError::Truncated { .. })
    ));
    assert!(matches!(
        MeshFrame::decode(Bytes::from_static(&[0, 0, 0, 0])),
        Err(FrameError::Malformed(_))
    ));
    assert_eq!(
        MeshFrame::decode(Bytes::from_static(&[0, 0, 0, 1, 0x7e])),
        Err(FrameError::UnknownKind(0x7e))
    );
    let huge = MeshFrame::Response(MeshResponse::ExecCommand(CommandResponse::ok(
        "x".repeat(MAX_MESH_FRAME_BYTES),
        0,
    )));
    assert!(matches!(huge.encode(), Err(FrameError::Oversized(_))));
}

#[test]
fn delta_chunks_are_bound_to_their_metadata() {
    let key = VaultKey::from_bytes([7; 32]);
    let chunk = chunk();
    assert_eq!(chunk.open(&key).unwrap(), b"delta");
    let tampers: [fn(&mut ProfileDeltaMeta); 6] = [
        |m| m.profile_id = "other".into(),
        |m| m.base_version = 3,
        |m| m.version = 6,
        |m| m.fencing_token = 10,
        |m| m.chunk_index = 1,
        |m| m.chunk_count = 1,
    ];
    for tamper in tampers {
        let mut forged = chunk.clone();
        tamper(&mut forged.meta);
        assert_eq!(forged.open(&key).unwrap_err().code, ErrorCode::AuthFailed);
    }
    assert!(chunk.open(&VaultKey::from_bytes([8; 32])).is_err());
}

#[test]
fn largest_delta_chunk_fits_a_frame_and_plaintext_is_refused() {
    let key = VaultKey::from_bytes([7; 32]);
    let max = MAX_PROFILE_DELTA_BLOB_BYTES - vanta_vault::MIN_BLOB_LEN;
    let mut meta = meta();
    meta.profile_id = "\u{1}".repeat(256);
    let full = ProfileDeltaChunk::seal(&key, meta.clone(), &vec![0; max]).unwrap();
    MeshFrame::Request(MeshRequest::PushProfileDelta(full))
        .encode()
        .unwrap();
    assert_eq!(
        ProfileDeltaChunk::seal(&key, meta.clone(), &vec![0; max + 1])
            .unwrap_err()
            .code,
        ErrorCode::LimitExceeded
    );
    let plaintext = ProfileDeltaChunk {
        meta,
        blob: Bytes::from_static(b"SQLite format 3\0 cookies and more"),
    };
    assert!(
        MeshFrame::Request(MeshRequest::PushProfileDelta(plaintext))
            .encode()
            .is_err()
    );
}

fn screencast(seq: u64, data: Vec<u8>) -> ScreencastFrame {
    ScreencastFrame {
        session_id: "sess".into(),
        seq,
        timestamp_ms: 3,
        keyframe: true,
        data: data.into(),
    }
}

fn fragments(frame: &ScreencastFrame, max: usize) -> Vec<ScreencastFragment> {
    frame
        .fragment(max)
        .unwrap()
        .into_iter()
        .map(|d| match d {
            MeshDatagram::Screencast(f) => f,
            other => panic!("unexpected {other:?}"),
        })
        .collect()
}

#[test]
fn screencast_reassembly_survives_reordering_duplication_and_loss() {
    let old = screencast(1, vec![1; 5000]);
    let new = screencast(2, (0..5000).map(|i| i as u8).collect());
    for datagram in new.fragment(1200).unwrap() {
        assert!(MeshFrame::Datagram(datagram).encode().unwrap().len() <= 1200);
    }
    let mut rx = ScreencastReassembler::new("sess");
    let old = fragments(&old, 1200);
    assert_eq!(rx.push(old[0].clone()), None);
    let mut parts = fragments(&new, 1200);
    parts.reverse();
    let last = parts.pop().unwrap();
    for part in parts {
        assert_eq!(rx.push(part.clone()), None);
        assert_eq!(rx.push(part), None);
        assert_eq!(rx.push(old[1].clone()), None);
    }
    assert_eq!(rx.push(last.clone()), Some(new));
    assert_eq!(rx.push(last), None);
    assert!(screencast(3, vec![1]).fragment(20).is_err());
    assert!(screencast(3, vec![]).fragment(1200).is_err());
}

proptest! {
    #[test]
    fn decode_never_panics(kind in any::<u8>(), payload in prop::collection::vec(any::<u8>(), 0..300)) {
        let mut buf = BytesMut::new();
        buf.put_u32(payload.len() as u32 + 1);
        buf.put_u8(kind);
        buf.put_slice(&payload);
        let _ = MeshFrame::decode(buf.freeze());
        let _ = MeshFrame::decode(payload.into());
    }

    #[test]
    fn reassembler_never_panics(parts in prop::collection::vec((0u64..3, any::<u16>(), 0u16..4), 0..40)) {
        let mut rx = ScreencastReassembler::new("s");
        for (seq, index, count) in parts {
            let _ = rx.push(ScreencastFragment {
                session_id: "s".into(), seq, timestamp_ms: 0, keyframe: false,
                index: index % 5, count, data: Bytes::from_static(b"x"),
            });
        }
    }
}

#[test]
fn live_view_frames_round_trip() {
    for frame in [
        MeshLiveViewFrame::Opened,
        MeshLiveViewFrame::Open(MeshLiveViewOpen {
            session_id: "s_1".into(),
            http_port: 10_001,
            http_ip: Some("203.0.113.7".parse().unwrap()),
        }),
    ] {
        let frame = MeshFrame::LiveView(frame);
        assert_eq!(MeshFrame::decode(frame.encode().unwrap()).unwrap(), frame);
    }
}
