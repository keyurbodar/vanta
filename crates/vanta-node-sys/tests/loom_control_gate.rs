#![forbid(unsafe_code)]

#[cfg(loom)]
mod loom_tests {
    use loom::sync::Arc;
    use loom::thread;
    use vanta_node_sys::ControlGate;
    use vanta_proto::{ControlMode, ErrorCode};

    #[test]
    fn loom_concurrent_acquire_vs_lock_read_only() {
        loom::model(|| {
            let gate = Arc::new(ControlGate::new("loom-sess", ControlMode::AgentActive));

            let g1 = Arc::clone(&gate);
            let t1 = thread::spawn(move || g1.acquire_human_control());

            let g2 = Arc::clone(&gate);
            let t2 = thread::spawn(move || g2.lock_read_only());

            let acquire_res = t1.join().expect("t1 panicked");
            let lock_gen = t2.join().expect("t2 panicked");

            assert_eq!(gate.mode(), ControlMode::ReadOnlyLocked);
            assert_eq!(
                gate.check_human_input().unwrap_err().code,
                ErrorCode::ReadOnlyViolation
            );
            assert!(gate.check_agent_action().is_ok());
            assert_eq!(
                gate.acquire_human_control().unwrap_err().code,
                ErrorCode::ReadOnlyViolation
            );
            assert_eq!(
                gate.release_human_control().unwrap_err().code,
                ErrorCode::ReadOnlyViolation
            );
            assert_eq!(gate.mode(), ControlMode::ReadOnlyLocked);

            match acquire_res {
                Ok(acq_gen) => {
                    assert!(acq_gen >= 1);
                    assert!(lock_gen >= 1);
                    assert_eq!(gate.generation(), 2);
                }
                Err(err) => {
                    assert_eq!(err.code, ErrorCode::ReadOnlyViolation);
                    assert_eq!(lock_gen, 1);
                    assert_eq!(gate.generation(), 1);
                }
            }
        });
    }

    #[test]
    fn loom_concurrent_acquire_release_and_check_agent_action() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(2);
        builder.check(|| {
            let gate = Arc::new(ControlGate::new("loom-sess", ControlMode::AgentActive));

            let g1 = Arc::clone(&gate);
            let t_acquire = thread::spawn(move || g1.acquire_human_control());

            let g2 = Arc::clone(&gate);
            let t_release = thread::spawn(move || g2.release_human_control());

            let g3 = Arc::clone(&gate);
            let t_check = thread::spawn(move || {
                let gen_before = g3.generation();
                let check = g3.check_agent_action();
                let gen_after = g3.generation();
                assert!(gen_before <= gen_after, "generation must never decrease");
                match check {
                    Ok(()) => {}
                    Err(err) => assert_eq!(
                        err.code,
                        ErrorCode::HumanTakeoverActive,
                        "unexpected check_agent_action error: {err:?}"
                    ),
                }
            });

            let acq = t_acquire.join().expect("t_acquire panicked");
            let rel = t_release.join().expect("t_release panicked");
            t_check.join().expect("t_check panicked");

            let acq_gen = acq.expect("acquire must succeed");
            let rel_gen = rel.expect("release must succeed");
            assert!(acq_gen >= 1);
            assert!(rel_gen <= gate.generation());

            match gate.mode() {
                ControlMode::HumanControl => assert_eq!(gate.generation(), 1),
                ControlMode::AgentActive => assert_eq!(gate.generation(), 2),
                ControlMode::ReadOnlyLocked => unreachable!("lock_read_only was never called"),
            }
        });
    }

    #[test]
    fn loom_three_way_acquire_release_lock_read_only() {
        loom::model(|| {
            let gate = Arc::new(ControlGate::new("loom-sess", ControlMode::AgentActive));

            let g1 = Arc::clone(&gate);
            let t1 = thread::spawn(move || g1.acquire_human_control());

            let g2 = Arc::clone(&gate);
            let t2 = thread::spawn(move || g2.release_human_control());

            let g3 = Arc::clone(&gate);
            let t3 = thread::spawn(move || g3.lock_read_only());

            let _ = t1.join().expect("t1");
            let _ = t2.join().expect("t2");
            let _ = t3.join().expect("t3");

            assert_eq!(gate.mode(), ControlMode::ReadOnlyLocked);
            assert_eq!(
                gate.check_human_input().unwrap_err().code,
                ErrorCode::ReadOnlyViolation
            );
            assert!(gate.check_agent_action().is_ok());
            assert!(gate.generation() >= 1 && gate.generation() <= 3);
        });
    }
}

#[cfg(not(loom))]
mod stress_tests {
    use std::sync::{Arc, Barrier};
    use std::thread;
    use vanta_node_sys::ControlGate;
    use vanta_proto::{ControlMode, ErrorCode};

    #[test]
    fn stress_concurrent_acquire_vs_lock_read_only() {
        for round in 0..200 {
            let gate = Arc::new(ControlGate::new(
                format!("stress-{round}"),
                ControlMode::AgentActive,
            ));
            let barrier = Arc::new(Barrier::new(2));

            let g1 = Arc::clone(&gate);
            let b1 = Arc::clone(&barrier);
            let t1 = thread::spawn(move || {
                b1.wait();
                g1.acquire_human_control()
            });

            let g2 = Arc::clone(&gate);
            let b2 = Arc::clone(&barrier);
            let t2 = thread::spawn(move || {
                b2.wait();
                g2.lock_read_only()
            });

            let acquire_res = t1.join().expect("t1 panicked");
            let lock_gen = t2.join().expect("t2 panicked");

            assert_eq!(gate.mode(), ControlMode::ReadOnlyLocked);
            assert_eq!(
                gate.check_human_input().unwrap_err().code,
                ErrorCode::ReadOnlyViolation
            );
            assert!(gate.check_agent_action().is_ok());
            assert_eq!(
                gate.acquire_human_control().unwrap_err().code,
                ErrorCode::ReadOnlyViolation
            );
            assert_eq!(
                gate.release_human_control().unwrap_err().code,
                ErrorCode::ReadOnlyViolation
            );

            match acquire_res {
                Ok(acq_gen) => {
                    assert!(acq_gen >= 1);
                    assert!(lock_gen >= 1);
                    assert_eq!(gate.generation(), 2);
                }
                Err(err) => {
                    assert_eq!(err.code, ErrorCode::ReadOnlyViolation);
                    assert_eq!(lock_gen, 1);
                    assert_eq!(gate.generation(), 1);
                }
            }
        }
    }

    #[test]
    fn stress_concurrent_acquire_release_and_check_agent_action() {
        for round in 0..200 {
            let gate = Arc::new(ControlGate::new(
                format!("stress-toggle-{round}"),
                ControlMode::AgentActive,
            ));
            let barrier = Arc::new(Barrier::new(3));

            let g1 = Arc::clone(&gate);
            let b1 = Arc::clone(&barrier);
            let t_acquire = thread::spawn(move || {
                b1.wait();
                g1.acquire_human_control()
            });

            let g2 = Arc::clone(&gate);
            let b2 = Arc::clone(&barrier);
            let t_release = thread::spawn(move || {
                b2.wait();
                g2.release_human_control()
            });

            let g3 = Arc::clone(&gate);
            let b3 = Arc::clone(&barrier);
            let t_check = thread::spawn(move || {
                b3.wait();
                let gen_before = g3.generation();
                let check = g3.check_agent_action();
                let gen_after = g3.generation();
                assert!(gen_before <= gen_after, "generation must never decrease");
                match check {
                    Ok(()) => {}
                    Err(err) => assert_eq!(err.code, ErrorCode::HumanTakeoverActive),
                }
            });

            let acq_gen = t_acquire
                .join()
                .expect("t_acquire")
                .expect("acquire must succeed");
            let rel_gen = t_release
                .join()
                .expect("t_release")
                .expect("release must succeed");
            t_check.join().expect("t_check");

            assert!(acq_gen >= 1);
            assert!(rel_gen <= gate.generation());
            match gate.mode() {
                ControlMode::HumanControl => assert_eq!(gate.generation(), 1),
                ControlMode::AgentActive => assert_eq!(gate.generation(), 2),
                ControlMode::ReadOnlyLocked => unreachable!("lock_read_only was never called"),
            }
        }
    }

    #[test]
    fn stress_three_way_acquire_release_lock_read_only() {
        for round in 0..200 {
            let gate = Arc::new(ControlGate::new(
                format!("stress-three-{round}"),
                ControlMode::AgentActive,
            ));
            let barrier = Arc::new(Barrier::new(3));

            let g1 = Arc::clone(&gate);
            let b1 = Arc::clone(&barrier);
            let t1 = thread::spawn(move || {
                b1.wait();
                g1.acquire_human_control()
            });

            let g2 = Arc::clone(&gate);
            let b2 = Arc::clone(&barrier);
            let t2 = thread::spawn(move || {
                b2.wait();
                g2.release_human_control()
            });

            let g3 = Arc::clone(&gate);
            let b3 = Arc::clone(&barrier);
            let t3 = thread::spawn(move || {
                b3.wait();
                g3.lock_read_only()
            });

            let _ = t1.join().expect("t1");
            let _ = t2.join().expect("t2");
            let _ = t3.join().expect("t3");

            assert_eq!(gate.mode(), ControlMode::ReadOnlyLocked);
            assert_eq!(
                gate.check_human_input().unwrap_err().code,
                ErrorCode::ReadOnlyViolation
            );
            assert!(gate.check_agent_action().is_ok());
            assert!(gate.generation() >= 1 && gate.generation() <= 3);
        }
    }
}
