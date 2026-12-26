#![cfg(target_os = "linux")]

mod common;

use serde_json::{Value, json};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, BufReader};

const DISPLAY: &str = ":9741";

async fn until(what: &str, check: impl Fn() -> bool) {
    for _ in 0..200 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{what} did not happen");
}

#[tokio::test]
async fn pid1_reaps_orphans_and_takes_its_x_server_down_with_it() {
    let headful = Path::new("/usr/bin/Xvfb").exists();
    let jail = TempDir::new().unwrap();
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_vanta-node"));
    command
        .args([
            "serve",
            "--pid1",
            "--bind",
            "127.0.0.1:0",
            "--cdp-port",
            "19741",
            "--jail-root",
        ])
        .arg(jail.path().join("jail"))
        .env_remove("VANTA_API_TOKEN")
        .env("NO_COLOR", "1")
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    if headful {
        command.args(["--headful", "--display", DISPLAY]);
    }
    let mut node = command.spawn().unwrap();
    let mut log = BufReader::new(node.stdout.take().unwrap()).lines();
    let addr = tokio::time::timeout(Duration::from_secs(15), async {
        while let Some(line) = log.next_line().await.unwrap() {
            if let Some((_, rest)) = line.split_once("http_addr=") {
                return rest.split(' ').next().unwrap().to_owned();
            }
        }
        panic!("the node ended before it was ready");
    })
    .await
    .unwrap();

    tokio::spawn(async move { while let Ok(Some(_)) = log.next_line().await {} });
    if headful {
        assert!(Path::new("/tmp/.X11-unix/X9741").exists());
    }

    let run = async |command: &str| -> Value {
        reqwest::Client::new()
            .post(format!("http://{addr}/v1/exec"))
            .json(&json!({
                "session_id": "s",
                "command": "proc",
                "args_json": json!({ "action": "exec", "command": command }).to_string(),
                "timeout_ms": 5_000,
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    };

    let pages = reqwest::get("http://127.0.0.1:19741/json/list").await;
    assert_eq!(pages.unwrap().json::<Value>().await.unwrap(), json!([]));

    let answer = run("setsid sleep 0.3 >/dev/null 2>&1 & echo $!").await;
    let output: Value = serde_json::from_str(answer["data_json"].as_str().unwrap()).unwrap();
    let orphan = output["stdout"].as_str().unwrap().trim().to_owned();
    let stat = format!("/proc/{orphan}/stat");
    let parent = std::fs::read_to_string(&stat).unwrap_or_default();
    let node_pid = node.id().unwrap().to_string();
    assert_eq!(
        parent.split_whitespace().nth(3),
        Some(node_pid.as_str()),
        "the orphan was not adopted: {parent}"
    );
    until("the orphan's reaping", || !Path::new(&stat).exists()).await;

    let answer = run("exit 7").await;
    assert!(answer.to_string().contains('7'), "{answer}");

    let terminated = std::process::Command::new("kill").arg(&node_pid).status();
    assert!(terminated.unwrap().success());
    let exit = tokio::time::timeout(Duration::from_secs(15), node.wait()).await;
    assert!(exit.unwrap().unwrap().success());
    until("Xvfb's exit", || {
        !Path::new("/tmp/.X11-unix/X9741").exists()
    })
    .await;
}
