#![forbid(unsafe_code)]

use std::sync::Arc;
use vanta_cdp_wire::{CdpMux, ClientId, ControlLock, MuxOutput, ReplyOrdering};

const INPUT_CLICK: &[u8] = br#"{"id":7,"method":"Input.dispatchMouseEvent","params":{"type":"mousePressed","x":10,"y":20,"button":"left"},"sessionId":"PAGE"}"#;

fn attached_mux(lock: Arc<ControlLock>) -> (CdpMux, ClientId, MuxOutput) {
    let mut mux = CdpMux::new(lock);
    let mut out = MuxOutput::new();
    let client = mux.add_client(ReplyOrdering::ArrivalOrder, &mut out);
    for frame in [
        r#"{"id":1,"result":{"sessionId":"ROOT"}}"#,
        r#"{"method":"Target.attachedToTarget","params":{"sessionId":"PAGE"},"sessionId":"ROOT"}"#,
    ] {
        mux.handle_engine_frame(frame.as_bytes(), &mut out)
            .expect("attach setup");
    }
    out.clear();
    (mux, client, out)
}

#[cfg(loom)]
mod loom_tests {
    use super::*;
    use loom::thread;
    use vanta_cdp_wire::{ClientOutcome, Destination};
    use vanta_proto::{ControlMode, ErrorCode};

    #[test]
    fn loom_concurrent_takeover_release_and_client_gating() {
        loom::model(|| {
            let lock = Arc::new(ControlLock::new(ControlMode::AgentActive));
            let (mut mux, client, mut out) = attached_mux(Arc::clone(&lock));

            let l1 = Arc::clone(&lock);
            let t_toggle = thread::spawn(move || {
                assert!(l1.take_over().is_ok());
                assert!(l1.release());
            });

            let t_client = thread::spawn(move || {
                let outcome = mux
                    .handle_client_frame(client, INPUT_CLICK, &mut out)
                    .expect("handle client frame");
                let forwarded_to_engine = out.frames().any(|(dst, _)| dst == Destination::Engine);
                match outcome {
                    ClientOutcome::Forwarded => assert!(forwarded_to_engine),
                    ClientOutcome::Rejected(ErrorCode::HumanTakeoverActive) => {
                        assert!(!forwarded_to_engine);
                    }
                    other => panic!("unexpected client outcome: {other:?}"),
                }
            });

            t_toggle.join().expect("t_toggle");
            t_client.join().expect("t_client");
            assert_eq!(lock.mode(), ControlMode::AgentActive);
        });
    }

    #[test]
    fn loom_concurrent_read_only_and_takeover_client_gating() {
        loom::model(|| {
            let lock = Arc::new(ControlLock::new(ControlMode::AgentActive));
            let (mut mux, client, mut out) = attached_mux(Arc::clone(&lock));

            let l1 = Arc::clone(&lock);
            let t_takeover = thread::spawn(move || l1.take_over());

            let l2 = Arc::clone(&lock);
            let t_readonly = thread::spawn(move || {
                l2.set(ControlMode::ReadOnlyLocked);
            });

            let t_client = thread::spawn(move || {
                let outcome = mux
                    .handle_client_frame(client, INPUT_CLICK, &mut out)
                    .expect("handle client frame");
                let forwarded_to_engine = out.frames().any(|(dst, _)| dst == Destination::Engine);
                match outcome {
                    ClientOutcome::Forwarded => assert!(forwarded_to_engine),
                    ClientOutcome::Rejected(
                        ErrorCode::HumanTakeoverActive | ErrorCode::ReadOnlyViolation,
                    ) => assert!(!forwarded_to_engine),
                    other => panic!("unexpected client outcome: {other:?}"),
                }
            });

            let takeover_res = t_takeover.join().expect("t_takeover");
            t_readonly.join().expect("t_readonly");
            t_client.join().expect("t_client");

            assert_eq!(lock.mode(), ControlMode::ReadOnlyLocked);
            assert_eq!(
                lock.take_over().unwrap_err().code,
                ErrorCode::ReadOnlyViolation
            );
            assert!(!lock.release());
            assert_eq!(lock.mode(), ControlMode::ReadOnlyLocked);
            match takeover_res {
                Ok(()) => {}
                Err(err) => assert_eq!(err.code, ErrorCode::ReadOnlyViolation),
            }
        });
    }
}

#[cfg(not(loom))]
mod stress_tests {
    use super::*;
    use std::sync::Barrier;
    use std::thread;
    use vanta_cdp_wire::{ClientOutcome, Destination};
    use vanta_proto::{ControlMode, ErrorCode};

    #[test]
    fn stress_concurrent_takeover_release_and_client_gating() {
        for _ in 0..200 {
            let lock = Arc::new(ControlLock::new(ControlMode::AgentActive));
            let (mut mux, client, mut out) = attached_mux(Arc::clone(&lock));
            let barrier = Arc::new(Barrier::new(2));

            let l1 = Arc::clone(&lock);
            let b1 = Arc::clone(&barrier);
            let t_toggle = thread::spawn(move || {
                b1.wait();
                assert!(l1.take_over().is_ok());
                assert!(l1.release());
            });

            let b2 = Arc::clone(&barrier);
            let t_client = thread::spawn(move || {
                b2.wait();
                let outcome = mux
                    .handle_client_frame(client, INPUT_CLICK, &mut out)
                    .expect("handle client frame");
                let forwarded_to_engine = out.frames().any(|(dst, _)| dst == Destination::Engine);
                match outcome {
                    ClientOutcome::Forwarded => assert!(forwarded_to_engine),
                    ClientOutcome::Rejected(ErrorCode::HumanTakeoverActive) => {
                        assert!(!forwarded_to_engine);
                    }
                    other => panic!("unexpected client outcome: {other:?}"),
                }
            });

            t_toggle.join().expect("t_toggle");
            t_client.join().expect("t_client");
            assert_eq!(lock.mode(), ControlMode::AgentActive);
        }
    }

    #[test]
    fn stress_concurrent_read_only_and_takeover_client_gating() {
        for _ in 0..200 {
            let lock = Arc::new(ControlLock::new(ControlMode::AgentActive));
            let (mut mux, client, mut out) = attached_mux(Arc::clone(&lock));
            let barrier = Arc::new(Barrier::new(3));

            let l1 = Arc::clone(&lock);
            let b1 = Arc::clone(&barrier);
            let t_takeover = thread::spawn(move || {
                b1.wait();
                l1.take_over()
            });

            let l2 = Arc::clone(&lock);
            let b2 = Arc::clone(&barrier);
            let t_readonly = thread::spawn(move || {
                b2.wait();
                l2.set(ControlMode::ReadOnlyLocked);
            });

            let b3 = Arc::clone(&barrier);
            let t_client = thread::spawn(move || {
                b3.wait();
                let outcome = mux
                    .handle_client_frame(client, INPUT_CLICK, &mut out)
                    .expect("handle client frame");
                let forwarded_to_engine = out.frames().any(|(dst, _)| dst == Destination::Engine);
                match outcome {
                    ClientOutcome::Forwarded => assert!(forwarded_to_engine),
                    ClientOutcome::Rejected(
                        ErrorCode::HumanTakeoverActive | ErrorCode::ReadOnlyViolation,
                    ) => assert!(!forwarded_to_engine),
                    other => panic!("unexpected client outcome: {other:?}"),
                }
            });

            let takeover_res = t_takeover.join().expect("t_takeover");
            t_readonly.join().expect("t_readonly");
            t_client.join().expect("t_client");

            assert_eq!(lock.mode(), ControlMode::ReadOnlyLocked);
            assert_eq!(
                lock.take_over().unwrap_err().code,
                ErrorCode::ReadOnlyViolation
            );
            assert!(!lock.release());
            assert_eq!(lock.mode(), ControlMode::ReadOnlyLocked);
            match takeover_res {
                Ok(()) => {}
                Err(err) => assert_eq!(err.code, ErrorCode::ReadOnlyViolation),
            }
        }
    }
}
