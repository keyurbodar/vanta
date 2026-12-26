#![forbid(unsafe_code)]

#[cfg(unix)]
mod unix_tests {
    use nix::errno::Errno;
    use nix::sys::signal::kill;
    use nix::unistd::Pid;
    use std::collections::BTreeMap;
    use std::time::{Duration, Instant};
    use tempfile::TempDir;
    use vanta_node_sys::ProcessRunner;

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

    async fn assert_pid_dead(pid: i32) {
        let deadline = Instant::now() + Duration::from_millis(500);
        while !is_dead(pid) {
            assert!(
                Instant::now() < deadline,
                "background child pid {pid} survived exec!"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn exec_kills_backgrounded_descendant_on_normal_exit() {
        let dir = TempDir::new().expect("tempdir");
        let runner = ProcessRunner::new(dir.path()).expect("runner");

        let out = runner
            .exec(
                "sh",
                &["-c".to_string(), "sleep 60 & echo $!".to_string()],
                &BTreeMap::new(),
                ".",
                5_000,
            )
            .await
            .expect("exec");

        assert!(!out.timed_out);
        assert_eq!(out.exit_code, Some(0));
        let bg_pid: i32 = out
            .stdout
            .trim()
            .parse()
            .expect("stdout should contain background pid");
        assert!(bg_pid > 0);
        assert_pid_dead(bg_pid).await;
    }

    #[tokio::test]
    async fn exec_kills_backgrounded_descendant_on_nonzero_exit() {
        let dir = TempDir::new().expect("tempdir");
        let runner = ProcessRunner::new(dir.path()).expect("runner");

        let out = runner
            .exec(
                "sh",
                &["-c".to_string(), "sleep 60 & echo $!; exit 7".to_string()],
                &BTreeMap::new(),
                ".",
                5_000,
            )
            .await
            .expect("exec");

        assert!(!out.timed_out);
        assert_eq!(out.exit_code, Some(7));
        let bg_pid: i32 = out
            .stdout
            .trim()
            .parse()
            .expect("stdout should contain background pid");
        assert!(bg_pid > 0);
        assert_pid_dead(bg_pid).await;
    }

    #[tokio::test]
    async fn exec_kills_backgrounded_descendant_on_timeout() {
        let dir = TempDir::new().expect("tempdir");
        let runner = ProcessRunner::new(dir.path()).expect("runner");

        let out = runner
            .exec(
                "sh",
                &["-c".to_string(), "sleep 60 & echo $!; sleep 60".to_string()],
                &BTreeMap::new(),
                ".",
                250,
            )
            .await
            .expect("exec");

        assert!(out.timed_out);
        assert_eq!(out.exit_code, None);
        let bg_pid: i32 = out
            .stdout
            .trim()
            .parse()
            .expect("stdout should contain background pid");
        assert!(bg_pid > 0);
        assert_pid_dead(bg_pid).await;
    }

    #[tokio::test]
    async fn spawn_kills_backgrounded_descendant_on_exit() {
        let dir = TempDir::new().expect("tempdir");
        let runner = ProcessRunner::new(dir.path()).expect("runner");

        let info = runner
            .spawn(
                "sh",
                &["-c".to_string(), "sleep 60 & echo $!".to_string()],
                &BTreeMap::new(),
                ".",
            )
            .await
            .expect("spawn");

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let status = runner.status(&info.id).expect("status");
            if !status.running {
                assert_eq!(status.exit_code, Some(0));
                break;
            }
            assert!(
                Instant::now() < deadline,
                "spawned leader did not exit in time"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let out = runner.read_output(&info.id).expect("read_output");
        let bg_pid: i32 = out
            .stdout
            .trim()
            .parse()
            .expect("stdout should contain background pid");
        assert!(bg_pid > 0);
        assert_pid_dead(bg_pid).await;
    }

    #[tokio::test]
    async fn spawn_bounds_finished_process_table() {
        let dir = TempDir::new().expect("tempdir");
        let runner = ProcessRunner::new(dir.path()).expect("runner");

        let total = 80;
        for _ in 0..total {
            runner
                .spawn("true", &[], &BTreeMap::new(), ".")
                .await
                .expect("spawn true");
        }

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let list = runner.list();
            if list.iter().all(|p| !p.running) && list.len() <= 64 {
                assert_eq!(
                    list.len(),
                    64,
                    "finished process table must retain at most 64 completed entries"
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "spawned processes did not finish and evict in time (len={})",
                list.len()
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }
}
