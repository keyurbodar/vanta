#![forbid(unsafe_code)]

#[cfg(unix)]
mod unix_pty_tests {
    use nix::errno::Errno;
    use nix::sys::signal::kill;
    use nix::unistd::Pid;
    use std::time::{Duration, Instant};
    use tempfile::TempDir;
    use vanta_node_sys::{PtyManager, PtySize};

    fn is_dead(pid: i32) -> bool {
        match kill(Pid::from_raw(pid), None) {
            Err(Errno::ESRCH) => true,
            Ok(()) | Err(Errno::EPERM) => {
                if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                    && let Some(after_comm) = stat.rsplit_once(") ").map(|(_, rest)| rest)
                {
                    return after_comm.starts_with('Z') || after_comm.starts_with('X');
                }
                false
            }
            Err(_) => false,
        }
    }

    fn wait_for_output_containing(
        mgr: &PtyManager,
        id: &str,
        needle: &str,
        timeout: Duration,
    ) -> String {
        let deadline = Instant::now() + timeout;
        let mut collected = String::new();
        while Instant::now() < deadline {
            let chunk = mgr.read(id, 65_536).expect("pty read");
            if !chunk.bytes.is_empty() {
                collected.push_str(&String::from_utf8_lossy(&chunk.bytes));
                if collected.contains(needle) {
                    return collected;
                }
            }
            if chunk.eof {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting for '{needle}' in PTY output; got: {collected:?}");
    }

    fn assert_pid_dead(pid: i32) {
        let deadline = Instant::now() + Duration::from_millis(500);
        while !is_dead(pid) {
            assert!(
                Instant::now() < deadline,
                "process pid {pid} survived PTY teardown!"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn pty_interactive_stdin_stdout_echo() {
        let dir = TempDir::new().expect("tempdir");
        let mgr = PtyManager::new(dir.path()).expect("pty manager");

        let handle = mgr
            .spawn("cat", &[], ".", PtySize::new(80, 24))
            .expect("spawn cat in pty");
        assert!(handle.running);
        assert!(handle.pid.is_some());

        let written = mgr.write(&handle.id, b"hello-vanta-pty\n").expect("write");
        assert_eq!(written, b"hello-vanta-pty\n".len());

        let out =
            wait_for_output_containing(&mgr, &handle.id, "hello-vanta-pty", Duration::from_secs(3));
        assert!(out.contains("hello-vanta-pty"));

        let closed = mgr.close(&handle.id).expect("close");
        assert!(!closed.running);
    }

    #[test]
    fn pty_resize_updates_kernel_winsize() {
        let dir = TempDir::new().expect("tempdir");
        let mgr = PtyManager::new(dir.path()).expect("pty manager");

        let handle = mgr
            .spawn(
                "sh",
                &[
                    "-c".to_string(),
                    "while read -r cmd; do stty size; done".to_string(),
                ],
                ".",
                PtySize::new(80, 24),
            )
            .expect("spawn sh in pty");

        mgr.write(&handle.id, b"check\n").expect("write check 1");
        let initial = wait_for_output_containing(&mgr, &handle.id, "24 80", Duration::from_secs(3));
        assert!(initial.contains("24 80"));

        let new_size = mgr.resize(&handle.id, 132, 43).expect("resize");
        assert_eq!(new_size, PtySize::new(132, 43));
        assert_eq!(mgr.status(&handle.id).expect("status").size, new_size);

        mgr.write(&handle.id, b"check\n").expect("write check 2");
        let resized =
            wait_for_output_containing(&mgr, &handle.id, "43 132", Duration::from_secs(3));
        assert!(resized.contains("43 132"));

        mgr.close(&handle.id).expect("close");
    }

    #[test]
    fn pty_close_kills_entire_process_group() {
        let dir = TempDir::new().expect("tempdir");
        let mgr = PtyManager::new(dir.path()).expect("pty manager");

        let handle = mgr
            .spawn(
                "sh",
                &[
                    "-c".to_string(),
                    "sleep 60 & echo BG_PID=$!; sleep 60".to_string(),
                ],
                ".",
                PtySize::default(),
            )
            .expect("spawn sh");

        let out = wait_for_output_containing(&mgr, &handle.id, "BG_PID=", Duration::from_secs(3));
        let bg_pid: i32 = out
            .split("BG_PID=")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|s| s.parse().ok())
            .expect("parse BG_PID from PTY output");
        assert!(bg_pid > 0);

        let closed = mgr.close(&handle.id).expect("close");
        assert!(!closed.running);
        assert!(mgr.status(&handle.id).is_err());

        if let Some(leader_pid) = handle.pid {
            assert_pid_dead(leader_pid as i32);
        }
        assert_pid_dead(bg_pid);
    }

    #[test]
    fn pty_drop_kills_entire_process_group() {
        let dir = TempDir::new().expect("tempdir");
        let (leader_pid, bg_pid) = {
            let mgr = PtyManager::new(dir.path()).expect("pty manager");
            let handle = mgr
                .spawn(
                    "sh",
                    &[
                        "-c".to_string(),
                        "sleep 60 & echo DROP_PID=$!; sleep 60".to_string(),
                    ],
                    ".",
                    PtySize::default(),
                )
                .expect("spawn sh");

            let out =
                wait_for_output_containing(&mgr, &handle.id, "DROP_PID=", Duration::from_secs(3));
            let bg_pid: i32 = out
                .split("DROP_PID=")
                .nth(1)
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|s| s.parse().ok())
                .expect("parse DROP_PID");
            (handle.pid.expect("leader pid") as i32, bg_pid)
        };

        assert_pid_dead(leader_pid);
        assert_pid_dead(bg_pid);
    }

    #[test]
    fn pty_rejects_jail_escape_cwd() {
        let dir = TempDir::new().expect("tempdir");
        let mgr = PtyManager::new(dir.path()).expect("pty manager");
        let err = mgr
            .spawn("sh", &[], "../../etc", PtySize::default())
            .expect_err("must reject jail escape");
        assert_eq!(err.code, vanta_proto::ErrorCode::PolicyDenied);
    }
}
