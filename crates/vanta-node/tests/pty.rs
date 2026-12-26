#![cfg(unix)]

mod common;

use common::Driver;
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;
use tempfile::TempDir;
use vanta_node::{NodeConfig, NodeRuntime};
use vanta_proto::ErrorCode;

async fn say(node: &Driver, id: &Value, line: &str) {
    node.ok("proc", json!({ "action": "stdin", "id": id, "data": line }))
        .await;
}

async fn hear(node: &Driver, id: &Value, wanted: &str) -> String {
    let mut heard = String::new();
    for _ in 0..500 {
        let output = node
            .ok("proc", json!({ "action": "stdout", "id": id }))
            .await;
        heard.push_str(output["data"].as_str().unwrap());
        if heard.contains(wanted) {
            return heard;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no {wanted:?} in {heard:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pty_is_typed_into_read_resized_and_killed() {
    let jail = TempDir::new().unwrap();
    let runtime = NodeRuntime::new_for_testing(NodeConfig {
        jail_root: jail.path().to_path_buf(),
        ..NodeConfig::default()
    })
    .unwrap();
    let node = Driver::new(&runtime, "s");
    let started = node
        .ok(
            "proc",
            json!({ "action": "pty", "command": "sh", "cols": 90, "rows": 30 }),
        )
        .await;
    let id = &started["id"];
    assert_eq!(started["size"], json!({ "cols": 90, "rows": 30 }));

    say(
        &node,
        id,
        "test -t 0 && echo is-$((40+2)); pwd; stty size\n",
    )
    .await;
    let heard = hear(&node, id, "30 90").await;
    assert!(heard.contains("is-42"), "{heard}");
    let root = jail.path().canonicalize().unwrap();
    assert!(heard.contains(root.to_str().unwrap()), "{heard}");

    node.ok(
        "proc",
        json!({ "action": "resize", "id": id, "cols": 132, "rows": "50" }),
    )
    .await;
    say(&node, id, "stty size\n").await;
    hear(&node, id, "50 132").await;

    let encoded = "ZWNobyBiYWNrLSQoKDIrMykpCg==";
    node.ok(
        "proc",
        json!({ "action": "stdin", "id": id, "data_base64": encoded }),
    )
    .await;
    hear(&node, id, "back-5").await;

    let listed = node.ok("proc", json!({ "action": "list" })).await;
    assert_eq!(listed["ptys"][0]["id"], *id);
    let status = node
        .ok("proc", json!({ "action": "status", "id": id }))
        .await;
    assert_eq!(status["running"], true);
    let killed = node.ok("proc", json!({ "action": "kill", "id": id })).await;
    assert_eq!(killed["running"], false);
    node.ok("proc", json!({ "action": "close", "id": id }))
        .await;
    let gone = node
        .run("proc", json!({ "action": "stdout", "id": id }))
        .await;
    assert_eq!(gone.unwrap_err().code, ErrorCode::NotFound);

    for bad in [
        json!({ "action": "pty", "cwd": "../.." }),
        json!({ "action": "pty", "cols": 70_000 }),
        json!({ "action": "resize", "id": id, "cols": 10 }),
    ] {
        assert!(node.run("proc", bad.clone()).await.is_err(), "{bad}");
    }

    let left = node.ok("proc", json!({ "action": "pty" })).await;
    runtime.shutdown().await;
    assert!(!Path::new(&format!("/proc/{}", left["pid"])).exists());
}
