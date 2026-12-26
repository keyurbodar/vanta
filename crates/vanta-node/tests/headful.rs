#![cfg(target_os = "linux")]

mod common;

use common::{Driver, Site, chrome_binary, eventually, node_config, peek};
use serde_json::json;
use std::path::Path;
use tempfile::TempDir;
use vanta_node::{NodeConfig, NodeRuntime, NodeServer};
use vanta_proto::{ErrorCode, RenderMode};

fn headful(config: NodeConfig, display: &str) -> NodeConfig {
    NodeConfig {
        render_mode: RenderMode::Headful,
        display: Some(display.to_owned()),
        ..config
    }
}

fn has_xvfb() -> bool {
    let found = Path::new("/usr/bin/Xvfb").exists();
    if !found {
        eprintln!("skipping: no Xvfb");
    }
    found
}

#[tokio::test]
async fn a_headful_node_without_a_display_does_not_start() {
    let jail = TempDir::new().unwrap();
    let base = || NodeConfig {
        jail_root: jail.path().to_path_buf(),
        ..NodeConfig::default()
    };

    let unreachable = "127.0.0.1:9731";
    let refused = NodeRuntime::start(headful(base(), unreachable)).await;
    assert_eq!(refused.err().unwrap().code, ErrorCode::NotReady);

    assert!(NodeRuntime::new(headful(base(), ":9731")).is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn computer_input_is_real_input_on_a_supervised_display() {
    let Some(chrome) = chrome_binary().filter(|_| has_xvfb()) else {
        return;
    };
    let page = "<body style='margin:0'><input id=i style='position:fixed;left:40px;top:120px;width:200px;height:40px'>
        <button id=b style='position:fixed;left:300px;top:200px;width:80px;height:60px'>b</button>
        <script>log=[];for(const t of ['mousedown','click','keydown'])
          addEventListener(t,e=>log.push([t,e.target.id,e.clientX||0,e.key||'']),true)</script>";
    let site = Site::start(vec![("/", "text/html", page.into())]).await;
    let jail = TempDir::new().unwrap();
    let runtime = NodeRuntime::start(headful(node_config(chrome, &jail), ":9732"))
        .await
        .unwrap();
    assert!(runtime.is_healthy());
    let xvfb = runtime.supervisor().list().remove(0).pid.unwrap();
    let server = NodeServer::bind(runtime.clone()).await.unwrap();

    let browser = Driver::new(&runtime, "x");
    browser.ok("open", json!({ "url": site.url("/") })).await;
    browser
        .ok("computer", json!({ "action": "click", "x": 340, "y": 230 }))
        .await;
    browser
        .ok("computer", json!({ "action": "click", "x": 100, "y": 140 }))
        .await;
    browser
        .ok("computer", json!({ "action": "type", "text": "Hi, X1!" }))
        .await;
    let typed = async || browser.eval("i.value").await;
    for _ in 0..50 {
        if typed().await == "Hi, X1!" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(typed().await, "Hi, X1!");
    let log = browser.eval("log").await;
    assert_eq!(log[0][1], "b", "{log}");

    assert!((log[0][2].as_i64().unwrap() - 340).abs() <= 1, "{log}");
    browser
        .ok("computer", json!({ "action": "key", "key": "Backspace" }))
        .await;
    for _ in 0..50 {
        if typed().await == "Hi, X1" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(typed().await, "Hi, X1");

    let typed_url = format!("{}#typed", site.url("/"));
    for step in [
        json!({ "action": "key", "key": "Control+l" }),
        json!({ "action": "type", "text": typed_url }),
        json!({ "action": "key", "key": "Enter" }),
    ] {
        browser.ok("computer", step).await;
    }
    let mut hash = json!(null);
    for _ in 0..50 {
        hash = browser.eval("location.hash").await;
        if hash == "#typed" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(hash, "#typed");

    assert_eq!(
        browser
            .eval("[screen.width,screen.height,outerWidth>1900]")
            .await,
        json!([1920, 1080, true])
    );

    browser
        .ok("computer", json!({ "action": "click", "x": 100, "y": 140 }))
        .await;
    let before = typed().await.as_str().unwrap().len();
    let typing = tokio::spawn({
        let browser = Driver::new(&runtime, "x");
        let long = "z".repeat(3_000);
        async move {
            browser
                .run("computer", json!({ "action": "type", "text": long }))
                .await
        }
    });
    while peek(&runtime, "x", "i.value.length")
        .await
        .as_u64()
        .unwrap()
        < before as u64 + 5
    {
        assert!(!typing.is_finished());
    }
    runtime.control("x").take_over().await.unwrap();
    let error = typing.await.unwrap().unwrap_err();
    assert_eq!(error.code, ErrorCode::HumanTakeoverActive);

    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let stopped = peek(&runtime, "x", "i.value.length").await;
    assert!(stopped.as_u64().unwrap() < before as u64 + 3_000);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    assert_eq!(peek(&runtime, "x", "i.value.length").await, stopped);
    runtime.control("x").release_human_control().unwrap();

    nix_kill(xvfb);
    eventually("the lost display", || !runtime.health().ok).await;
    eventually("a new display", || runtime.health().ok).await;
    let xvfb = runtime.supervisor().list().remove(0).pid.unwrap();
    server.shutdown().await;
    runtime.shutdown().await;
    eventually("Xvfb's exit", || {
        !Path::new(&format!("/proc/{xvfb}")).exists()
    })
    .await;
}

fn nix_kill(pid: u32) {
    let killed = std::process::Command::new("kill")
        .arg(pid.to_string())
        .status()
        .unwrap();
    assert!(killed.success());
}
