use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use vanta_node_sys::{
    ChildSpec, ControlGate, JailedFs, MockRecorderBackend, ProcessRunner, ProcessSignal,
    ProcessState, ProcessSupervisor, RecordingConfig, RecordingManager, RecordingState,
    RestartPolicy, VideoInputFormat, build_ffmpeg_args,
};
use vanta_proto::{ControlMode, ErrorCode};
use vanta_telemetry::{Category, TelemetryConfig, TelemetrySession};
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

#[test]
fn control_gate_atomic_transitions_readonly_lock_and_telemetry() {
    let telemetry = Arc::new(TelemetrySession::new(TelemetryConfig::default()));
    let gate = ControlGate::with_telemetry(
        "sess-control-1",
        ControlMode::AgentActive,
        Arc::clone(&telemetry),
    );

    assert_eq!(gate.mode(), ControlMode::AgentActive);
    assert_eq!(gate.generation(), 0);
    assert!(gate.is_agent_active());
    assert!(gate.check_agent_action().is_ok());
    assert_eq!(
        gate.check_human_input().unwrap_err().code,
        ErrorCode::PolicyDenied
    );

    let g1 = gate.acquire_human_control().expect("acquire");
    assert_eq!(g1, 1);
    assert!(gate.is_human_control());
    assert!(gate.check_human_input().is_ok());
    assert_eq!(
        gate.check_agent_action().unwrap_err().code,
        ErrorCode::HumanTakeoverActive
    );

    assert_eq!(gate.acquire_human_control().expect("idempotent"), 1);

    let g2 = gate.release_human_control().expect("release");
    assert_eq!(g2, 2);
    assert!(gate.is_agent_active());
    assert!(gate.check_agent_action().is_ok());

    let g3 = gate.lock_read_only();
    assert_eq!(g3, 3);
    assert!(gate.is_read_only());

    assert_eq!(gate.lock_read_only(), 3);

    assert_eq!(
        gate.check_human_input().unwrap_err().code,
        ErrorCode::ReadOnlyViolation
    );
    assert_eq!(
        gate.acquire_human_control().unwrap_err().code,
        ErrorCode::ReadOnlyViolation
    );
    assert_eq!(
        gate.release_human_control().unwrap_err().code,
        ErrorCode::ReadOnlyViolation
    );

    assert!(gate.check_agent_action().is_ok());

    let snap = gate.snapshot();
    assert_eq!(snap.session_id, "sess-control-1");
    assert_eq!(snap.mode, ControlMode::ReadOnlyLocked);
    assert_eq!(snap.generation, 3);

    let events = telemetry.drain();
    assert_eq!(events.len(), 3);
    assert!(events.iter().all(|e| e.event.category == Category::Audit));
    assert_eq!(
        events[0].event.payload["control_mode"],
        serde_json::json!("human-control")
    );
    assert_eq!(
        events[1].event.payload["control_mode"],
        serde_json::json!("agent-active")
    );
    assert_eq!(
        events[2].event.payload["control_mode"],
        serde_json::json!("read-only-locked")
    );
}

#[test]
fn jailed_fs_crud_zip_and_strict_traversal_defense() {
    let jail_dir = TempDir::new().expect("temp jail");
    let outside_dir = TempDir::new().expect("temp outside");
    let outside_secret = outside_dir.path().join("secret.txt");
    std::fs::write(&outside_secret, b"top-secret").expect("write outside");

    let fs = JailedFs::new(jail_dir.path()).expect("init jailed fs");

    let dir_entry = fs.mkdir("workspace/sub", true).expect("mkdir");
    assert!(dir_entry.is_dir);
    assert_eq!(dir_entry.path, "workspace/sub");

    let written = fs
        .write("workspace/sub/hello.txt", b"hello vanta")
        .expect("write");
    assert!(written.is_file);
    assert_eq!(written.size_bytes, b"hello vanta".len() as u64);

    assert_eq!(
        fs.read("workspace/sub/hello.txt").expect("read"),
        b"hello vanta"
    );

    let stat = fs.stat("workspace/sub/hello.txt").expect("stat");
    assert_eq!(stat.path, "workspace/sub/hello.txt");

    let listed = fs.list("workspace/sub").expect("list");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].path, "workspace/sub/hello.txt");

    let moved = fs
        .move_path("workspace/sub/hello.txt", "workspace/moved.txt")
        .expect("move");
    assert_eq!(moved.path, "workspace/moved.txt");
    assert_eq!(
        fs.read("workspace/moved.txt").expect("read moved"),
        b"hello vanta"
    );

    let archive = fs
        .zip_dir("workspace", "archives/bundle.zip")
        .expect("zip_dir");
    assert!(archive.is_file);
    assert!(archive.size_bytes > 0);

    let extracted = fs
        .unzip_archive("archives/bundle.zip", "restored")
        .expect("unzip");
    assert!(extracted.iter().any(|p| p == "restored/moved.txt"));
    assert_eq!(
        fs.read("restored/moved.txt").expect("read restored"),
        b"hello vanta"
    );

    fs.delete("workspace/moved.txt", false)
        .expect("delete file");
    assert_eq!(
        fs.read("workspace/moved.txt").unwrap_err().code,
        ErrorCode::NotFound
    );
    fs.delete("workspace", true).expect("delete dir");

    for attack in [
        "../../etc/passwd",
        "restored/../../etc/passwd",
        "/etc/passwd",
        "../outside",
    ] {
        assert_eq!(
            fs.read(attack).unwrap_err().code,
            ErrorCode::PolicyDenied,
            "read attack '{attack}' should be PolicyDenied"
        );
        assert_eq!(
            fs.write(attack, b"x").unwrap_err().code,
            ErrorCode::PolicyDenied,
            "write attack '{attack}' should be PolicyDenied"
        );
    }

    assert_eq!(
        fs.delete(".", true).unwrap_err().code,
        ErrorCode::PolicyDenied
    );

    #[cfg(unix)]
    {
        let escape_link = jail_dir.path().join("escape_link");
        std::os::unix::fs::symlink(&outside_secret, &escape_link).expect("create symlink");
        assert_eq!(
            fs.read("escape_link").unwrap_err().code,
            ErrorCode::PolicyDenied
        );
        assert_eq!(
            fs.write("escape_link", b"overwrite").unwrap_err().code,
            ErrorCode::PolicyDenied
        );

        let escape_dir_link = jail_dir.path().join("escape_dir");
        std::os::unix::fs::symlink(outside_dir.path(), &escape_dir_link)
            .expect("create dir symlink");
        assert_eq!(
            fs.write("escape_dir/pwn.txt", b"pwn").unwrap_err().code,
            ErrorCode::PolicyDenied
        );
    }

    let evil_zip_path = jail_dir.path().join("evil.zip");
    {
        let f = File::create(&evil_zip_path).expect("create evil zip");
        let mut zw = ZipWriter::new(f);
        zw.start_file("../pwned.txt", SimpleFileOptions::default())
            .expect("start evil entry");
        zw.write_all(b"evil").expect("write evil entry");
        zw.finish().expect("finish evil zip");
    }
    assert_eq!(
        fs.unzip_archive("evil.zip", "out").unwrap_err().code,
        ErrorCode::PolicyDenied
    );
}

#[tokio::test]
async fn jailed_fs_watch_receives_events() {
    let jail_dir = TempDir::new().expect("temp jail");
    let fs = JailedFs::new(jail_dir.path()).expect("init jailed fs");
    let mut watcher = fs.watch(".", 32).expect("watch");

    fs.write("watched.txt", b"ping").expect("write watched");

    let evt = tokio::time::timeout(Duration::from_secs(3), watcher.recv())
        .await
        .expect("watch event timeout")
        .expect("watch channel open");
    assert!(!evt.kind.is_empty());
}

#[tokio::test]
async fn recording_manager_concurrent_multi_recording_and_arg_builder() {
    let cfg = RecordingConfig {
        output_path: PathBuf::from("/tmp/rec-a.mp4"),
        display: ":99".to_string(),
        width: 1920,
        height: 1080,
        fps: 30,
        crf: 20,
        input_format: VideoInputFormat::X11Grab,
        max_duration_secs: Some(60),
    };
    let args = build_ffmpeg_args(&cfg).expect("build args");
    assert!(args.contains(&"x11grab".to_string()));
    assert!(args.contains(&"libx264".to_string()));
    assert!(args.contains(&"ultrafast".to_string()));
    assert!(args.contains(&"zerolatency".to_string()));
    assert!(args.contains(&"frag_keyframe+empty_moov+default_base_moof".to_string()));
    assert!(args.contains(&"-t".to_string()));

    let raw_cfg = RecordingConfig {
        output_path: PathBuf::from("/tmp/rec-b.mp4"),
        input_format: VideoInputFormat::RawVideo,
        ..RecordingConfig::default()
    };
    let raw_args = build_ffmpeg_args(&raw_cfg).expect("build raw args");
    assert!(raw_args.contains(&"rawvideo".to_string()));
    assert!(raw_args.contains(&"pipe:0".to_string()));

    let mock = Arc::new(MockRecorderBackend::new(8192));
    let telemetry = Arc::new(TelemetrySession::new(TelemetryConfig::default()));
    let mgr = RecordingManager::new(mock.clone()).with_telemetry(Arc::clone(&telemetry));

    let a = mgr.start("rec-a", cfg.clone()).await.expect("start rec-a");
    let b = mgr.start("rec-b", raw_cfg).await.expect("start rec-b");
    assert_eq!(a.state, RecordingState::Recording);
    assert_eq!(b.state, RecordingState::Recording);

    assert_eq!(
        mgr.start("rec-a", cfg).await.unwrap_err().code,
        ErrorCode::AlreadyExists
    );

    let list = mgr.list();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].id, "rec-a");
    assert_eq!(list[1].id, "rec-b");

    let stopped_a = mgr.stop("rec-a").await.expect("stop rec-a");
    assert_eq!(stopped_a.state, RecordingState::Stopped);
    assert_eq!(stopped_a.bytes_written, 8192);
    assert!(stopped_a.stopped_at_ms.is_some());

    assert_eq!(
        mgr.get("rec-a").expect("get").state,
        RecordingState::Stopped
    );
    assert_eq!(
        mgr.get("rec-b").expect("get").state,
        RecordingState::Recording
    );

    let remaining = mgr.stop_all().await;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, "rec-b");
    assert!(mock.calls().iter().all(|c| c.stopped));
    assert_eq!(telemetry.published_count(), 4);
}

#[tokio::test]
async fn process_runner_exec_timeout_jail_and_spawn_lifecycle() {
    let jail_dir = TempDir::new().expect("temp jail");
    let runner = ProcessRunner::with_max_output_bytes(jail_dir.path(), 4096).expect("runner");

    let out = runner
        .exec(
            "echo",
            &["hello-hb".to_string()],
            &BTreeMap::new(),
            ".",
            5_000,
        )
        .await
        .expect("exec echo");
    assert_eq!(out.exit_code, Some(0));
    assert_eq!(out.stdout.trim(), "hello-hb");
    assert!(!out.timed_out);

    let mut env = BTreeMap::new();
    env.insert("VANTA_TEST_VAR".to_string(), "42".to_string());
    let sh_out = runner
        .exec(
            "sh",
            &[
                "-c".to_string(),
                "echo out:$VANTA_TEST_VAR; echo err:warn >&2; exit 3".to_string(),
            ],
            &env,
            ".",
            5_000,
        )
        .await
        .expect("exec sh");
    assert_eq!(sh_out.exit_code, Some(3));
    assert_eq!(sh_out.stdout.trim(), "out:42");
    assert_eq!(sh_out.stderr.trim(), "err:warn");
    assert!(!sh_out.timed_out);

    let timed = runner
        .exec("sleep", &["10".to_string()], &BTreeMap::new(), ".", 120)
        .await
        .expect("exec sleep timeout");
    assert!(timed.timed_out);
    assert_eq!(timed.exit_code, None);

    assert_eq!(
        runner
            .exec(
                "echo",
                &["x".to_string()],
                &BTreeMap::new(),
                "../../etc",
                1_000
            )
            .await
            .unwrap_err()
            .code,
        ErrorCode::PolicyDenied
    );

    let spawned = runner
        .spawn(
            "sh",
            &["-c".to_string(), "echo started-bg; sleep 10".to_string()],
            &BTreeMap::new(),
            ".",
        )
        .await
        .expect("spawn");
    assert!(spawned.running);
    assert!(spawned.pid.is_some());

    let mut collected = String::new();
    for _ in 0..30 {
        let chunk = runner.read_output(&spawned.id).expect("read_output");
        collected.push_str(&chunk.stdout);
        if collected.contains("started-bg") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(collected.contains("started-bg"));

    let st = runner.status(&spawned.id).expect("status");
    assert!(st.running);

    runner
        .signal(&spawned.id, ProcessSignal::SigTerm)
        .expect("signal SIGTERM");

    let killed = runner.kill(&spawned.id).await.expect("kill");
    assert!(!killed.running);
    assert_eq!(runner.list().len(), 1);
}

#[tokio::test]
async fn process_supervisor_spawn_restart_policy_and_clean_shutdown() {
    let telemetry = Arc::new(TelemetrySession::new(TelemetryConfig::default()));
    let supervisor = ProcessSupervisor::with_config(30, 120, Some(Arc::clone(&telemetry)));

    let mut sleeper = ChildSpec::new("sleeper", "sleep");
    sleeper.args = vec!["30".to_string()];
    sleeper.restart_policy = RestartPolicy::Never;
    sleeper.stop_timeout_ms = 500;
    supervisor.spawn(sleeper).expect("spawn sleeper");

    let dup = ChildSpec::new("sleeper", "sleep");
    assert_eq!(
        supervisor.spawn(dup).unwrap_err().code,
        ErrorCode::AlreadyExists
    );

    let mut running_seen = false;
    for _ in 0..40 {
        let st = supervisor.status("sleeper").expect("status");
        if st.state == ProcessState::Running && st.pid.is_some() {
            running_seen = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(running_seen, "sleeper should reach Running with PID");

    let mut crasher = ChildSpec::new("crasher", "sh");
    crasher.args = vec!["-c".to_string(), "exit 1".to_string()];
    crasher.restart_policy = RestartPolicy::OnFailure;
    crasher.stop_timeout_ms = 300;
    supervisor.spawn(crasher).expect("spawn crasher");

    let mut restarts_seen = 0;
    for _ in 0..50 {
        let st = supervisor.status("crasher").expect("crasher status");
        restarts_seen = st.restarts;
        if restarts_seen >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        restarts_seen >= 2,
        "expected >= 2 restarts for failing child, got {restarts_seen}"
    );

    let final_statuses = supervisor.shutdown_all().await;
    assert_eq!(final_statuses.len(), 2);
    for st in &final_statuses {
        assert_eq!(st.state, ProcessState::Stopped);
        assert_eq!(st.pid, None);
    }
    assert!(telemetry.published_count() >= 2);
}

#[test]
fn jailed_fs_rejects_zip_bomb_and_validates_zip_slip_before_writing() {
    let jail_dir = TempDir::new().expect("temp jail");
    let fs = JailedFs::new(jail_dir.path()).expect("init jailed fs");

    let bomb_zip = jail_dir.path().join("bomb.zip");
    {
        let f = File::create(&bomb_zip).expect("create bomb zip");
        let mut zw = ZipWriter::new(f);
        let opts =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        zw.start_file("zeros.bin", opts).expect("start bomb entry");
        let zeros = vec![0u8; 2 * 1024 * 1024];
        zw.write_all(&zeros).expect("write bomb entry");
        zw.finish().expect("finish bomb zip");
    }
    let err = fs
        .unzip_archive("bomb.zip", "bomb_out")
        .expect_err("zip bomb must be rejected");
    assert_eq!(err.code, ErrorCode::LimitExceeded);
    assert!(
        !jail_dir.path().join("bomb_out/zeros.bin").exists(),
        "zip bomb entry must never be written"
    );

    let slip_zip = jail_dir.path().join("slip_second.zip");
    {
        let f = File::create(&slip_zip).expect("create slip zip");
        let mut zw = ZipWriter::new(f);
        zw.start_file("good.txt", SimpleFileOptions::default())
            .expect("start good entry");
        zw.write_all(b"harmless").expect("write good entry");
        zw.start_file("../escape.txt", SimpleFileOptions::default())
            .expect("start evil entry");
        zw.write_all(b"evil").expect("write evil entry");
        zw.finish().expect("finish slip zip");
    }
    let err = fs
        .unzip_archive("slip_second.zip", "slip_out")
        .expect_err("zip slip must be rejected");
    assert_eq!(err.code, ErrorCode::PolicyDenied);
    assert!(
        !jail_dir.path().join("slip_out/good.txt").exists(),
        "no entries may be written when any entry fails Zip Slip validation"
    );
}

#[cfg(unix)]
#[test]
fn jailed_fs_delete_symlink_preserves_target_and_write_refuses_symlink() {
    let jail_dir = TempDir::new().expect("temp jail");
    let outside_dir = TempDir::new().expect("temp outside");
    let outside_file = outside_dir.path().join("outside.txt");
    std::fs::write(&outside_file, b"outside-intact").expect("write outside");

    let fs = JailedFs::new(jail_dir.path()).expect("init jailed fs");
    fs.write("real.txt", b"keep-me").expect("write real.txt");

    let in_jail_link = jail_dir.path().join("alias.txt");
    std::os::unix::fs::symlink(jail_dir.path().join("real.txt"), &in_jail_link)
        .expect("create in-jail symlink");

    let write_err = fs
        .write("alias.txt", b"overwritten")
        .expect_err("write through symlink must fail closed with O_NOFOLLOW");
    assert_eq!(write_err.code, ErrorCode::PolicyDenied);
    assert_eq!(fs.read("real.txt").expect("read real.txt"), b"keep-me");

    fs.delete("alias.txt", false).expect("delete symlink");
    assert!(!in_jail_link.exists());
    assert_eq!(
        fs.read("real.txt")
            .expect("target must survive symlink delete"),
        b"keep-me"
    );

    let ext_link = jail_dir.path().join("ext_link.txt");
    std::os::unix::fs::symlink(&outside_file, &ext_link).expect("create external symlink");
    fs.delete("ext_link.txt", false)
        .expect("delete external symlink");
    assert!(std::fs::symlink_metadata(&ext_link).is_err());
    assert_eq!(
        std::fs::read(&outside_file).expect("outside file must remain intact"),
        b"outside-intact"
    );
}

#[tokio::test]
async fn process_runner_does_not_inherit_parent_secrets() {
    if std::env::var("VANTA_CTL_JWT_SECRET").is_err() {
        let exe = std::env::current_exe().expect("current_exe");
        let status = std::process::Command::new(exe)
            .args([
                "--exact",
                "process_runner_does_not_inherit_parent_secrets",
                "--nocapture",
            ])
            .env("VANTA_CTL_JWT_SECRET", "super-secret-jwt-value")
            .status()
            .expect("spawn child test");
        assert!(status.success(), "child secret-scrubbing test failed");
        return;
    }

    assert_eq!(
        std::env::var("VANTA_CTL_JWT_SECRET").as_deref(),
        Ok("super-secret-jwt-value")
    );

    let jail_dir = TempDir::new().expect("temp jail");
    let runner = ProcessRunner::new(jail_dir.path()).expect("runner");

    let out = runner
        .exec(
            "sh",
            &[
                "-c".to_string(),
                "printf 'SECRET=%s|HOME=%s|LANG=%s' \"$VANTA_CTL_JWT_SECRET\" \"$HOME\" \"$LANG\""
                    .to_string(),
            ],
            &BTreeMap::new(),
            ".",
            5_000,
        )
        .await
        .expect("exec env check");
    assert_eq!(out.exit_code, Some(0));
    let expected_home = std::fs::canonicalize(jail_dir.path())
        .expect("canon jail")
        .display()
        .to_string();
    assert_eq!(
        out.stdout,
        format!("SECRET=|HOME={expected_home}|LANG=C.UTF-8")
    );
}

#[cfg(unix)]
fn zip_entries(path: &std::path::Path) -> BTreeMap<String, String> {
    let mut archive = zip::ZipArchive::new(File::open(path).expect("open zip")).expect("zip");
    (0..archive.len())
        .map(|idx| {
            let mut entry = archive.by_index(idx).expect("entry");
            let mut body = String::new();
            std::io::Read::read_to_string(&mut entry, &mut body).expect("read entry");
            (entry.name().to_string(), body)
        })
        .collect()
}

#[cfg(unix)]
#[test]
fn zip_dir_never_follows_symlinks() {
    use std::os::unix::fs::symlink;

    let outside = TempDir::new().expect("outside");
    std::fs::write(outside.path().join("secret.txt"), "HOST-SECRET").expect("secret");
    let jail_dir = TempDir::new().expect("temp jail");
    let fs = JailedFs::new(jail_dir.path()).expect("init jailed fs");
    fs.write("src/sub/ok.txt", b"ok").expect("write ok");
    let link = jail_dir.path().join("src/sub/link");

    for target in [
        outside.path().join("secret.txt"),
        outside.path().to_path_buf(),
        outside.path().join("missing"),
    ] {
        symlink(&target, &link).expect("symlink");
        let err = fs.zip_dir("src", "out.zip").unwrap_err();
        assert_eq!(err.code, ErrorCode::PolicyDenied, "target {target:?}");
        std::fs::remove_file(&link).expect("remove link");
    }

    symlink(jail_dir.path().join("src/sub/ok.txt"), &link).expect("symlink");
    fs.zip_dir("src", "out.zip").expect("zip");
    let entries = zip_entries(&jail_dir.path().join("out.zip"));
    assert_eq!(
        entries.keys().map(String::as_str).collect::<Vec<_>>(),
        ["sub/", "sub/ok.txt"]
    );
    assert_eq!(entries["sub/ok.txt"], "ok");

    std::fs::write(jail_dir.path().join("victim"), "keep").expect("victim");
    symlink(
        jail_dir.path().join("victim"),
        jail_dir.path().join("dst.zip"),
    )
    .expect("symlink");
    assert_eq!(
        fs.zip_dir("src", "dst.zip").unwrap_err().code,
        ErrorCode::PolicyDenied
    );
    assert_eq!(fs.read("victim").expect("read victim"), b"keep");
}

#[cfg(target_os = "linux")]
#[test]
fn zip_dir_symlink_swap_race_never_leaks_host_files() {
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    let outside = TempDir::new().expect("outside");
    std::fs::write(outside.path().join("data.txt"), "HOST-SECRET").expect("secret");
    let jail_dir = TempDir::new().expect("temp jail");
    let fs = JailedFs::new(jail_dir.path()).expect("init jailed fs");
    fs.write("src/dir/data.txt", b"safe").expect("write");
    fs.write("src/file.txt", b"safe").expect("write");

    let stop = AtomicBool::new(false);
    let mut archives = 0;
    std::thread::scope(|scope| {
        for (name, target) in [
            ("dir", outside.path().to_path_buf()),
            ("file.txt", outside.path().join("data.txt")),
        ] {
            let live = jail_dir.path().join("src").join(name);
            let parked = jail_dir.path().join(format!("parked-{name}"));
            let stop = &stop;
            scope.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    std::fs::rename(&live, &parked).expect("park");
                    symlink(&target, &live).expect("swap in symlink");
                    std::fs::remove_file(&live).expect("remove symlink");
                    std::fs::rename(&parked, &live).expect("restore");
                    std::thread::sleep(Duration::from_micros(20));
                }
            });
        }

        let mut leaked = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while !leaked && Instant::now() < deadline {
            if fs.zip_dir("src", "out.zip").is_ok() {
                archives += 1;
                leaked = zip_entries(&jail_dir.path().join("out.zip"))
                    .values()
                    .any(|body| body.contains("HOST-SECRET"));
            }
        }
        stop.store(true, Ordering::Relaxed);
        assert!(!leaked, "host file leaked into archive");
    });
    assert!(archives > 0, "race never produced an archive to inspect");
}

#[cfg(target_os = "linux")]
fn live_jail_processes(jail: &std::path::Path) -> Vec<String> {
    let home = format!("HOME={}", jail.canonicalize().expect("jail").display());
    std::fs::read_dir("/proc")
        .expect("read /proc")
        .flatten()
        .filter(|entry| {
            std::fs::read(entry.path().join("environ")).is_ok_and(|environ| {
                environ
                    .split(|byte| *byte == 0)
                    .any(|var| var == home.as_bytes())
            })
        })
        .filter_map(|entry| std::fs::read_to_string(entry.path().join("comm")).ok())
        .map(|comm| comm.trim().to_string())
        .collect()
}

#[cfg(target_os = "linux")]
async fn wait_for_jail_processes(jail: &std::path::Path, done: impl Fn(&[String]) -> bool) {
    let mut live = Vec::new();
    for _ in 0..200 {
        live = live_jail_processes(jail);
        if done(&live) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("unexpected live processes: {live:?}");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn process_group_cleanup_leaves_no_orphans() {
    let jail_dir = TempDir::new().expect("temp jail");
    let jail = jail_dir.path();
    let runner = ProcessRunner::new(jail).expect("runner");
    let args = ["-c".to_string(), "sleep 60 & wait".to_string()];
    let env = BTreeMap::new();
    let sleeping = |live: &[String]| live.iter().any(|comm| comm == "sleep");

    let (out, ()) = tokio::join!(
        runner.exec("sh", &args, &env, ".", 1_000),
        wait_for_jail_processes(jail, sleeping)
    );
    assert!(out.expect("exec").timed_out);
    wait_for_jail_processes(jail, <[String]>::is_empty).await;

    tokio::select! {
        _ = runner.exec("sh", &args, &env, ".", 60_000) => panic!("exec finished early"),
        () = wait_for_jail_processes(jail, sleeping) => {}
    }
    wait_for_jail_processes(jail, <[String]>::is_empty).await;

    let spawned = runner.spawn("sh", &args, &env, ".").await.expect("spawn");
    wait_for_jail_processes(jail, sleeping).await;
    assert!(!runner.kill(&spawned.id).await.expect("kill").running);
    wait_for_jail_processes(jail, <[String]>::is_empty).await;

    let spawned = runner.spawn("sh", &args, &env, ".").await.expect("spawn");
    wait_for_jail_processes(jail, sleeping).await;
    runner
        .signal(&spawned.id, ProcessSignal::SigTerm)
        .expect("SIGTERM");
    wait_for_jail_processes(jail, <[String]>::is_empty).await;
}
