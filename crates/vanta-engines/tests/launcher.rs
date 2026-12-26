#![cfg(unix)]

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use vanta_engines::{
    EngineLauncher, EngineLocator, EngineProcess, LaunchOptions, LaunchPlan, ProbeConfig,
    TokioProcessLauncher, build_launch_plan,
};
use vanta_proto::{EngineKind, ErrorCode};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("hb-launcher-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn script(&self, body: &str) -> PathBuf {
        let path = self.0.join("engine");

        let status = std::process::Command::new("sh")
            .args([
                "-c",
                r#"printf '#!/bin/sh\n%s\n' "$1" > "$2" && chmod 755 "$2""#,
            ])
            .arg("sh")
            .arg(body)
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success());
        path
    }

    fn fake_engine(&self) -> PathBuf {
        let test_binary = std::env::current_exe().unwrap();
        self.script(&format!(
            "export VANTA_FAKE_ARGS=\"$*\"\necho \"$*\" > '{}'\n\
             exec '{}' --exact fake_engine --ignored --nocapture",
            self.0.join("args").display(),
            test_binary.display()
        ))
    }

    fn logged_args(&self) -> String {
        std::fs::read_to_string(self.0.join("args")).unwrap()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
#[ignore = "helper process for the other tests"]
fn fake_engine() {
    let Ok(args) = std::env::var("VANTA_FAKE_ARGS") else {
        return;
    };
    let words: Vec<&str> = args.split(' ').collect();
    let value = |name: &str| {
        words
            .iter()
            .find_map(|word| word.strip_prefix(&format!("{name}=")))
    };
    let port = value("--remote-debugging-port")
        .or_else(|| {
            let at = words.iter().position(|word| *word == "--port")?;
            words.get(at + 1).copied()
        })
        .unwrap();
    let listener = std::net::TcpListener::bind(format!("127.0.0.1:{port}")).unwrap();
    let port = listener.local_addr().unwrap().port();
    if let Some(dir) = value("--user-data-dir") {
        std::fs::write(
            Path::new(dir).join("DevToolsActivePort"),
            format!("{port}\n/devtools/browser/x"),
        )
        .unwrap();
    }
    for stream in listener.incoming() {
        let mut stream = stream.unwrap();
        let mut request = [0; 2048];
        let read = stream.read(&mut request).unwrap();
        let request = String::from_utf8_lossy(&request[..read]).into_owned();
        if request.starts_with("GET /json/version ") {
            let body = format!(
                r#"{{"Browser":"Fake/{}","webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/browser/x"}}"#,
                std::process::id()
            );
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
            stream.write_all((head + &body).as_bytes()).unwrap();
        } else {
            stream
                .write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
                .unwrap();
            let _ = stream.read(&mut [0; 256]).unwrap();
            std::process::exit(0);
        }
    }
}

fn launcher(engine: EngineKind, binary: PathBuf) -> TokioProcessLauncher {
    let mut launcher =
        TokioProcessLauncher::new(EngineLocator::default().with_override(engine, binary));
    launcher.probe = ProbeConfig {
        timeout: Duration::from_secs(10),
        ..ProbeConfig::default()
    };
    launcher
}

fn plan(engine: EngineKind) -> LaunchPlan {
    build_launch_plan(LaunchOptions::for_engine(engine)).unwrap()
}

fn profile_in(args: &str) -> PathBuf {
    args.split_whitespace()
        .find_map(|arg| arg.strip_prefix("--user-data-dir="))
        .unwrap()
        .into()
}

fn process_exists(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

#[tokio::test]
async fn launches_probes_and_cleans_up() {
    let dir = TempDir::new("ok");
    let launcher = launcher(EngineKind::Chrome, dir.fake_engine());
    let plan = plan(EngineKind::Chrome);
    let (first, second) = tokio::join!(launcher.launch(&plan), launcher.launch(&plan));
    let (mut first, second) = (first.unwrap(), second.unwrap());
    assert_ne!(first.endpoint.port, second.endpoint.port);
    let pid = first.process.pid().unwrap();
    assert_eq!(
        first.endpoint.browser_version,
        Some(format!("Fake/{pid}")),
        "the endpoint belongs to the launched process"
    );
    assert!(first.process.is_alive());

    let started = std::time::Instant::now();
    first.process.shutdown().await.unwrap();
    assert!(
        started.elapsed() < launcher.shutdown_grace,
        "closes when asked, without waiting to be killed"
    );
    assert!(!process_exists(pid));
    second.process.shutdown().await.unwrap();
    assert!(!profile_in(&dir.logged_args()).exists());
}

#[tokio::test]
async fn throwaway_profile_is_private_and_removed_on_drop() {
    let dir = TempDir::new("drop");
    let launcher = launcher(EngineKind::Chrome, dir.fake_engine());
    let engine = launcher.launch(&plan(EngineKind::Chrome)).await.unwrap();
    let pid = engine.process.pid().unwrap();
    let profile = profile_in(&dir.logged_args());
    let mode = std::fs::metadata(&profile).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    drop(engine);
    assert!(!profile.exists());

    for _ in 0..100 {
        if !process_exists(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("dropped engine is still running");
}

#[tokio::test]
async fn persistent_profile_survives_and_its_stale_port_is_ignored() {
    let dir = TempDir::new("persist");
    let profile = dir.0.join("profile");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("DevToolsActivePort"), "1\n/stale").unwrap();
    let plan = build_launch_plan(LaunchOptions {
        user_data_dir: Some(profile.clone()),
        ..LaunchOptions::default()
    })
    .unwrap();
    let engine = launcher(EngineKind::Chrome, dir.fake_engine())
        .launch(&plan)
        .await
        .unwrap();
    assert_ne!(engine.endpoint.port, 1);
    engine.process.shutdown().await.unwrap();
    assert!(profile.exists());
}

#[tokio::test]
async fn engines_that_cannot_pick_a_port_are_given_one() {
    let dir = TempDir::new("obscura");
    let launcher = launcher(EngineKind::Obscura, dir.fake_engine());
    let engine = launcher.launch(&plan(EngineKind::Obscura)).await.unwrap();
    let port = engine.endpoint.port;
    assert!(dir.logged_args().contains(&format!("--port {port}")));
    engine.process.shutdown().await.unwrap();
}

#[tokio::test]
async fn early_exit_is_a_crash_with_stderr() {
    let dir = TempDir::new("crash");
    let script = dir.script("echo 'no usable sandbox' >&2; exit 7");
    let started = std::time::Instant::now();
    let error = launcher(EngineKind::Chrome, script)
        .launch(&plan(EngineKind::Chrome))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::TargetCrashed);
    assert!(error.message.contains('7'), "{error}");
    assert!(error.detail.unwrap().contains("no usable sandbox"));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "no full timeout"
    );
}

#[tokio::test]
async fn silent_engine_times_out_and_is_killed() {
    let dir = TempDir::new("silent");
    let pid_file = dir.0.join("pid");
    let script = dir.script(&format!(
        "echo $$ > '{}'; exec sleep 60",
        pid_file.display()
    ));
    let mut launcher = launcher(EngineKind::Chrome, script);
    launcher.probe.timeout = Duration::from_millis(500);
    let error = launcher
        .launch(&plan(EngineKind::Chrome))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Timeout);
    let pid = std::fs::read_to_string(pid_file).unwrap();
    assert!(!process_exists(pid.trim().parse().unwrap()));
}

#[tokio::test]
async fn a_taken_port_is_refused_before_launch() {
    let dir = TempDir::new("port");
    let holder = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let plan = build_launch_plan(LaunchOptions {
        debug_port: holder.local_addr().unwrap().port(),
        ..LaunchOptions::default()
    })
    .unwrap();
    let error = launcher(EngineKind::Chrome, dir.fake_engine())
        .launch(&plan)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::AlreadyExists);
    assert!(!dir.0.join("args").exists(), "nothing was started");
}

#[tokio::test]
async fn a_missing_binary_is_not_found() {
    let error = TokioProcessLauncher::new(EngineLocator::default())
        .launch(&plan(EngineKind::BloodBrowser))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::NotFound);
}

#[tokio::test]
async fn firefox_prefs_keep_the_users_lines() {
    let dir = TempDir::new("firefox");
    let profile = dir.0.join("profile");
    std::fs::create_dir_all(&profile).unwrap();
    let prefs = profile.join("user.js");
    std::fs::write(&prefs, "user_pref(\"mine\", 1);").unwrap();
    let launcher = launcher(EngineKind::Firefox, dir.script("exit 1"));
    let launch = |proxy_url: Option<String>| {
        build_launch_plan(LaunchOptions {
            user_data_dir: Some(profile.clone()),
            proxy_url,
            ..LaunchOptions::for_engine(EngineKind::Firefox)
        })
        .unwrap()
    };
    for proxy in [Some("http://proxy:3128".to_string()), None] {
        launcher.launch(&launch(proxy)).await.unwrap_err();
    }
    let text = std::fs::read_to_string(&prefs).unwrap();
    assert!(text.starts_with("user_pref(\"mine\", 1);\n"));
    assert_eq!(text.matches("BEGIN vanta").count(), 1);
    assert!(text.contains(r#"user_pref("network.proxy.type", 5);"#));
    assert!(!text.contains("3128"));
}
