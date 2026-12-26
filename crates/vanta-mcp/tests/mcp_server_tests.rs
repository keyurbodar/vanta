use std::sync::{Arc, Mutex};

use http_body_util::BodyExt;
use rmcp::{ServerHandler, ServiceExt};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use vanta_mcp::{
    DEFAULT_TIMEOUT_MS, McpCommandExecutor, PROTOCOL_VERSION_2025_11_25,
    PROTOCOL_VERSION_2026_07_28, RESOURCE_TEMPLATE_SESSION_SNAPSHOT, RESOURCE_URI_ACTIVE_SNAPSHOT,
    RESOURCE_URI_SESSIONS, SUPPORTED_PROTOCOL_VERSIONS, VantaMcpServer, async_trait,
    build_tool_catalog, find_mcp_tool, streamable_http_service, wrap_structured_result,
};
use vanta_proto::{CommandRequest, CommandResponse, ErrorCode, VantaError, canonical_commands};

struct MockExecutor {
    recorded: Mutex<Vec<CommandRequest>>,
    responder: Box<dyn Fn(&CommandRequest) -> CommandResponse + Send + Sync>,
}

impl MockExecutor {
    fn new(responder: impl Fn(&CommandRequest) -> CommandResponse + Send + Sync + 'static) -> Self {
        Self {
            recorded: Mutex::new(Vec::new()),
            responder: Box::new(responder),
        }
    }

    fn shared(
        responder: impl Fn(&CommandRequest) -> CommandResponse + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self::new(responder))
    }

    fn take_recorded(&self) -> Vec<CommandRequest> {
        let mut guard = self.recorded.lock().expect("lock recorded");
        std::mem::take(&mut *guard)
    }
}

#[async_trait]
impl McpCommandExecutor for MockExecutor {
    async fn execute(&self, req: CommandRequest) -> CommandResponse {
        let resp = (self.responder)(&req);
        self.recorded.lock().expect("lock recorded").push(req);
        resp
    }
}

async fn post(
    exec: &Arc<MockExecutor>,
    raw: &str,
    headers: &[(&str, &str)],
) -> http::Response<String> {
    let mut request = http::Request::post("/mcp")
        .header("host", "ctl.example.com")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let request = request.body(raw.to_owned()).expect("request");
    let response = streamable_http_service(Arc::clone(exec))
        .handle(request)
        .await;
    let (parts, body) = response.into_parts();
    let bytes = body.collect().await.expect("body").to_bytes();
    let text = String::from_utf8(bytes.to_vec()).expect("UTF-8");
    http::Response::from_parts(parts, text)
}

async fn rpc(exec: &Arc<MockExecutor>, raw: &str) -> Option<String> {
    let response = post(exec, raw, &[]).await;
    if response.status() == http::StatusCode::ACCEPTED {
        return None;
    }
    assert_eq!(response.headers()["content-type"], "application/json");
    Some(response.into_body())
}

#[test]
fn catalog_matches_canonical_commands_and_excludes_plugins() {
    let expected: Vec<_> = canonical_commands()
        .iter()
        .filter(|spec| spec.expose_mcp)
        .collect();
    let catalog = build_tool_catalog();

    assert_eq!(catalog.len(), expected.len());
    assert!(
        !catalog.iter().any(|t| t.name == "plugin"),
        "plugin tool must never be exposed"
    );
    assert!(
        !catalog.iter().any(|t| t.name == "auth"),
        "expose_mcp=false commands must not be exposed"
    );
    assert!(find_mcp_tool("plugin").is_none());
    assert!(find_mcp_tool("auth").is_none());

    for (tool, spec) in catalog.iter().zip(expected.iter()) {
        assert_eq!(tool.name.as_ref(), spec.name);
        assert_eq!(tool.description.as_deref(), Some(spec.summary));

        let schema = tool.schema_as_json_value();
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["properties"]["session_id"]["type"], "string");
        assert_eq!(schema["properties"]["timeout_ms"]["type"], "integer");

        let orig: Value = serde_json::from_str(spec.input_schema_json).expect("valid orig schema");
        if let Some(orig_props) = orig["properties"].as_object() {
            for (key, val) in orig_props {
                assert_eq!(&schema["properties"][key], val);
            }
        }
        if let Some(orig_req) = orig.get("required") {
            assert_eq!(schema.get("required"), Some(orig_req));
        }

        let ann = tool.annotations.as_ref().expect("tool annotations present");
        assert_eq!(ann.read_only_hint, Some(!spec.mutates_page));
        assert_eq!(ann.destructive_hint, Some(spec.mutates_page));
    }
}

#[test]
fn wrap_structured_result_wraps_non_objects_and_preserves_objects() {
    assert_eq!(
        wrap_structured_result(r#"{"url":"https://example.com"}"#),
        json!({"url": "https://example.com"})
    );
    assert_eq!(wrap_structured_result("42"), json!({"result": 42}));
    assert_eq!(
        wrap_structured_result(r#""hello""#),
        json!({"result": "hello"})
    );
    assert_eq!(
        wrap_structured_result(r#"[1,2,3]"#),
        json!({"result": [1, 2, 3]})
    );
    assert_eq!(wrap_structured_result("null"), json!({"result": null}));
    assert_eq!(
        wrap_structured_result("not-json"),
        json!({"result": "not-json"})
    );
}

#[tokio::test]
async fn initialize_negotiates_both_protocol_versions_and_discover_advertises_both() {
    let exec = MockExecutor::shared(|_| CommandResponse::ok("{}", 1));

    for version in [PROTOCOL_VERSION_2025_11_25, PROTOCOL_VERSION_2026_07_28] {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": version,
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "1.0.0" }
            }
        });
        let raw = rpc(&exec, &req.to_string()).await.expect("response");
        let parsed: Value = serde_json::from_str(&raw).expect("valid json");

        assert_eq!(parsed["jsonrpc"], "2.0");
        assert_eq!(parsed["id"], 1);
        assert_eq!(
            parsed["result"]["protocolVersion"],
            PROTOCOL_VERSION_2025_11_25
        );
        assert_eq!(parsed["result"]["serverInfo"]["name"], "vanta");
        assert!(parsed["result"]["capabilities"]["tools"].is_object());
        assert!(parsed["result"]["capabilities"]["resources"].is_object());
    }

    let fallback_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "initialize",
        "params": {
            "protocolVersion": "1999-01-01",
            "capabilities": {},
            "clientInfo": { "name": "test-client", "version": "1.0.0" }
        }
    });
    let raw = rpc(&exec, &fallback_req.to_string())
        .await
        .expect("response");
    let parsed: Value = serde_json::from_str(&raw).expect("valid json");
    assert_eq!(
        parsed["result"]["protocolVersion"],
        PROTOCOL_VERSION_2025_11_25
    );

    let modern = async |method: &str| {
        let request = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": method,
            "params": { "_meta": {
                "io.modelcontextprotocol/protocolVersion": PROTOCOL_VERSION_2026_07_28,
                "io.modelcontextprotocol/clientInfo": { "name": "test", "version": "1" },
                "io.modelcontextprotocol/clientCapabilities": {},
            } },
        });
        let headers = [
            ("mcp-protocol-version", PROTOCOL_VERSION_2026_07_28),
            ("mcp-method", method),
        ];
        let response = post(&exec, &request.to_string(), &headers).await;
        assert_eq!(response.status(), 200, "{method}: {}", response.body());
        serde_json::from_str::<Value>(response.body()).expect("valid json")
    };
    let listed = modern("tools/list").await;
    let tools = listed["result"]["tools"].as_array().expect("tools");
    assert_eq!(tools.len(), build_tool_catalog().len());
    let parsed = modern("server/discover").await;
    let versions: Vec<&str> = parsed["result"]["supportedVersions"]
        .as_array()
        .expect("supportedVersions array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(
        versions,
        vec![PROTOCOL_VERSION_2025_11_25, PROTOCOL_VERSION_2026_07_28]
    );
}

#[tokio::test]
async fn tools_list_and_tools_call_extract_metadata_wrap_results_and_propagate_errors() {
    let exec = MockExecutor::shared(|req| match req.command.as_str() {
        "open" => CommandResponse::ok(r#"{"title":"Example","status":200}"#, 12),
        "get" => CommandResponse::ok(r#""Page Title""#, 5),
        "click" => CommandResponse::err(
            VantaError::with_detail(ErrorCode::NotFound, "element not found", "@e99"),
            3,
        ),
        _ => CommandResponse::ok("{}", 1),
    });

    let list_req = json!({ "jsonrpc": "2.0", "id": 10, "method": "tools/list" });
    let raw = rpc(&exec, &list_req.to_string()).await.expect("response");
    let parsed: Value = serde_json::from_str(&raw).expect("valid json");
    let tools = parsed["result"]["tools"].as_array().expect("tools array");
    let expected_count = canonical_commands().iter().filter(|c| c.expose_mcp).count();
    assert_eq!(tools.len(), expected_count);
    assert!(!tools.iter().any(|t| t["name"] == "plugin"));

    let call_open = json!({
        "jsonrpc": "2.0",
        "id": 11,
        "method": "tools/call",
        "params": {
            "name": "open",
            "arguments": {
                "url": "https://example.com",
                "session_id": "sess-123",
                "timeout_ms": 15000
            }
        }
    });
    let raw = rpc(&exec, &call_open.to_string()).await.expect("response");
    let parsed: Value = serde_json::from_str(&raw).expect("valid json");
    assert_eq!(parsed["result"]["isError"], false);
    assert_eq!(
        parsed["result"]["structuredContent"],
        json!({"title": "Example", "status": 200})
    );

    let recorded = exec.take_recorded();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].command, "open");
    assert_eq!(recorded[0].session_id.as_deref(), Some("sess-123"));
    assert_eq!(recorded[0].timeout_ms, 15_000);
    let forwarded_args: Value = serde_json::from_str(&recorded[0].args_json).expect("valid args");
    assert_eq!(forwarded_args, json!({"url": "https://example.com"}));
    assert!(forwarded_args.get("session_id").is_none());
    assert!(forwarded_args.get("timeout_ms").is_none());

    let call_get = json!({
        "jsonrpc": "2.0",
        "id": 12,
        "method": "tools/call",
        "params": {
            "name": "get",
            "arguments": { "kind": "title" }
        }
    });
    let raw = rpc(&exec, &call_get.to_string()).await.expect("response");
    let parsed: Value = serde_json::from_str(&raw).expect("valid json");
    assert_eq!(parsed["result"]["isError"], false);
    assert_eq!(
        parsed["result"]["structuredContent"],
        json!({"result": "Page Title"})
    );
    let recorded = exec.take_recorded();
    assert_eq!(recorded[0].session_id, None);
    assert_eq!(recorded[0].timeout_ms, DEFAULT_TIMEOUT_MS);

    let call_click = json!({
        "jsonrpc": "2.0",
        "id": 13,
        "method": "tools/call",
        "params": {
            "name": "click",
            "arguments": { "target": "@e99" }
        }
    });
    let raw = rpc(&exec, &call_click.to_string()).await.expect("response");
    let parsed: Value = serde_json::from_str(&raw).expect("valid json");
    assert_eq!(parsed["result"]["isError"], true);
    assert_eq!(parsed["result"]["structuredContent"]["code"], "not_found");
    assert_eq!(
        parsed["result"]["structuredContent"]["message"],
        "element not found"
    );
    assert_eq!(parsed["result"]["structuredContent"]["detail"], "@e99");

    let call_plugin = json!({
        "jsonrpc": "2.0",
        "id": 14,
        "method": "tools/call",
        "params": { "name": "plugin", "arguments": {} }
    });
    let raw = rpc(&exec, &call_plugin.to_string())
        .await
        .expect("response");
    let parsed: Value = serde_json::from_str(&raw).expect("valid json");
    assert_eq!(parsed["error"]["code"], -32601);
}

#[tokio::test]
async fn resources_list_templates_and_read_all_three_uris_and_errors() {
    let exec = MockExecutor::shared(|req| match req.command.as_str() {
        "session" => CommandResponse::ok(r#"[{"id":"s1","state":"ready"}]"#, 4),
        "snapshot" => match req.session_id.as_deref() {
            None => CommandResponse::ok(r#"{"session":"active","refs":["@e1"]}"#, 7),
            Some("sess-42") => CommandResponse::ok(r#"{"session":"sess-42","refs":["@e7"]}"#, 8),
            Some(other) => CommandResponse::err(
                VantaError::new(ErrorCode::NotFound, format!("session '{other}' not found")),
                2,
            ),
        },
        _ => CommandResponse::ok("{}", 1),
    });

    let raw = rpc(
        &exec,
        &json!({"jsonrpc": "2.0", "id": 20, "method": "resources/list"}).to_string(),
    )
    .await
    .expect("response");
    let parsed: Value = serde_json::from_str(&raw).expect("valid json");
    let uris: Vec<&str> = parsed["result"]["resources"]
        .as_array()
        .expect("resources array")
        .iter()
        .filter_map(|r| r["uri"].as_str())
        .collect();
    assert_eq!(
        uris,
        vec![RESOURCE_URI_SESSIONS, RESOURCE_URI_ACTIVE_SNAPSHOT]
    );

    let raw = rpc(
        &exec,
        &json!({"jsonrpc": "2.0", "id": 21, "method": "resources/templates/list"}).to_string(),
    )
    .await
    .expect("response");
    let parsed: Value = serde_json::from_str(&raw).expect("valid json");
    let templates = parsed["result"]["resourceTemplates"]
        .as_array()
        .expect("templates array");
    assert_eq!(templates.len(), 1);
    assert_eq!(
        templates[0]["uriTemplate"],
        RESOURCE_TEMPLATE_SESSION_SNAPSHOT
    );

    let raw = rpc(
        &exec,
        &json!({
            "jsonrpc": "2.0",
            "id": 22,
            "method": "resources/read",
            "params": { "uri": RESOURCE_URI_SESSIONS }
        })
        .to_string(),
    )
    .await
    .expect("response");
    let parsed: Value = serde_json::from_str(&raw).expect("valid json");
    assert_eq!(
        parsed["result"]["contents"][0]["uri"],
        RESOURCE_URI_SESSIONS
    );
    assert_eq!(
        parsed["result"]["contents"][0]["mimeType"],
        "application/json"
    );
    assert_eq!(
        parsed["result"]["contents"][0]["text"],
        r#"[{"id":"s1","state":"ready"}]"#
    );

    let raw = rpc(
        &exec,
        &json!({
            "jsonrpc": "2.0",
            "id": 23,
            "method": "resources/read",
            "params": { "uri": RESOURCE_URI_ACTIVE_SNAPSHOT }
        })
        .to_string(),
    )
    .await
    .expect("response");
    let parsed: Value = serde_json::from_str(&raw).expect("valid json");
    assert_eq!(
        parsed["result"]["contents"][0]["text"],
        r#"{"session":"active","refs":["@e1"]}"#
    );

    let specific_uri = "vanta://sessions/sess-42/snapshot";
    let raw = rpc(
        &exec,
        &json!({
            "jsonrpc": "2.0",
            "id": 24,
            "method": "resources/read",
            "params": { "uri": specific_uri }
        })
        .to_string(),
    )
    .await
    .expect("response");
    let parsed: Value = serde_json::from_str(&raw).expect("valid json");
    assert_eq!(parsed["result"]["contents"][0]["uri"], specific_uri);
    assert_eq!(
        parsed["result"]["contents"][0]["text"],
        r#"{"session":"sess-42","refs":["@e7"]}"#
    );

    let recorded = exec.take_recorded();
    assert_eq!(recorded.len(), 3);
    assert_eq!(recorded[0].command, "session");
    assert_eq!(recorded[0].args_json, r#"{"action":"list"}"#);
    assert_eq!(recorded[0].session_id, None);

    assert_eq!(recorded[1].command, "snapshot");
    assert_eq!(recorded[1].session_id, None);

    assert_eq!(recorded[2].command, "snapshot");
    assert_eq!(recorded[2].session_id.as_deref(), Some("sess-42"));

    let raw = rpc(
        &exec,
        &json!({
            "jsonrpc": "2.0",
            "id": 25,
            "method": "resources/read",
            "params": { "uri": "vanta://sessions/missing/snapshot" }
        })
        .to_string(),
    )
    .await
    .expect("response");
    let parsed: Value = serde_json::from_str(&raw).expect("valid json");
    assert_eq!(parsed["error"]["code"], -32002);
    assert_eq!(parsed["error"]["data"]["code"], "not_found");

    let raw = rpc(
        &exec,
        &json!({
            "jsonrpc": "2.0",
            "id": 26,
            "method": "resources/read",
            "params": { "uri": "vanta://unknown" }
        })
        .to_string(),
    )
    .await
    .expect("response");
    let parsed: Value = serde_json::from_str(&raw).expect("valid json");
    assert_eq!(parsed["error"]["code"], -32002);
}

#[tokio::test]
async fn notifications_return_none_and_invalid_json_returns_parse_error() {
    let exec = MockExecutor::shared(|_| CommandResponse::ok("{}", 1));

    let notif = json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    });
    assert!(rpc(&exec, &notif.to_string()).await.is_none());

    let parse_err = rpc(&exec, "{not valid json")
        .await
        .expect("parse error response");
    let parsed: Value = serde_json::from_str(&parse_err).expect("valid json");
    assert_eq!(parsed["error"]["code"], -32700);
}

#[tokio::test]
async fn rmcp_server_handler_runs_over_async_transport() {
    let exec = Arc::new(MockExecutor::new(|req| match req.command.as_str() {
        "snapshot" => CommandResponse::ok(r#"{"nodes":3}"#, 2),
        _ => CommandResponse::ok("true", 1),
    }));

    let server = VantaMcpServer::from_arc(Arc::clone(&exec));
    assert_eq!(
        server.supported_protocol_versions().as_ref(),
        SUPPORTED_PROTOCOL_VERSIONS
    );

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_task = tokio::spawn(async move {
        let running = server.serve(server_io).await.expect("serve server");
        let _ = running.waiting().await;
    });

    let (read_half, mut write_half) = tokio::io::split(client_io);
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();

    let init_msg = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": PROTOCOL_VERSION_2025_11_25,
            "capabilities": {},
            "clientInfo": { "name": "rmcp-duplex-test", "version": "0.1.0" }
        }
    });
    write_half
        .write_all(format!("{init_msg}\n").as_bytes())
        .await
        .expect("write init");
    write_half.flush().await.expect("flush init");

    line.clear();
    reader.read_line(&mut line).await.expect("read init resp");
    let init_resp: Value = serde_json::from_str(&line).expect("parse init resp");
    assert_eq!(
        init_resp["result"]["protocolVersion"],
        PROTOCOL_VERSION_2025_11_25
    );
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "vanta");

    let initialized = json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    });
    write_half
        .write_all(format!("{initialized}\n").as_bytes())
        .await
        .expect("write initialized");
    write_half.flush().await.expect("flush initialized");

    let call_msg = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "snapshot",
            "arguments": { "interactive": true, "session_id": "s-live" }
        }
    });
    write_half
        .write_all(format!("{call_msg}\n").as_bytes())
        .await
        .expect("write call");
    write_half.flush().await.expect("flush call");

    line.clear();
    reader.read_line(&mut line).await.expect("read call resp");
    let call_resp: Value = serde_json::from_str(&line).expect("parse call resp");
    assert_eq!(call_resp["result"]["isError"], false);
    assert_eq!(
        call_resp["result"]["structuredContent"],
        json!({"nodes": 3})
    );

    let read_msg = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "resources/read",
        "params": { "uri": "vanta://sessions/s-live/snapshot" }
    });
    write_half
        .write_all(format!("{read_msg}\n").as_bytes())
        .await
        .expect("write read");
    write_half.flush().await.expect("flush read");

    line.clear();
    reader
        .read_line(&mut line)
        .await
        .expect("read resource resp");
    let read_resp: Value = serde_json::from_str(&line).expect("parse read resp");
    assert_eq!(read_resp["result"]["contents"][0]["text"], r#"{"nodes":3}"#);

    drop(write_half);
    drop(reader);
    server_task.await.expect("server task exit cleanly");
}

#[tokio::test]
async fn streamable_http_follows_the_spec() {
    let exec = MockExecutor::shared(|_| CommandResponse::ok("{}", 1));
    let ping = json!({ "jsonrpc": "2.0", "id": "p", "method": "ping" }).to_string();

    let pong = post(&exec, &ping, &[]).await;
    assert_eq!(pong.status(), 200);
    assert!(pong.headers().get("mcp-session-id").is_none());
    let pong: Value = serde_json::from_str(pong.body()).expect("valid json");
    assert_eq!(pong, json!({ "jsonrpc": "2.0", "id": "p", "result": {} }));

    let stale = post(&exec, &ping, &[("mcp-protocol-version", "1999-01-01")]).await;
    assert_eq!(stale.status(), 400);

    let unknown = json!({ "jsonrpc": "2.0", "id": 1, "method": "nope" }).to_string();
    let unknown = rpc(&exec, &unknown).await.expect("response");
    assert_eq!(
        serde_json::from_str::<Value>(&unknown).expect("json")["error"]["code"],
        -32601
    );

    for (method, accept, content_type, expected) in [
        ("GET", "text/event-stream", "application/json", 405),
        ("DELETE", "*/*", "application/json", 405),
        ("POST", "application/json", "application/json", 406),
        (
            "POST",
            "application/json, text/event-stream",
            "text/plain",
            415,
        ),
    ] {
        let request = http::Request::builder()
            .method(method)
            .uri("/mcp")
            .header("host", "ctl.example.com")
            .header("accept", accept)
            .header("content-type", content_type)
            .body(ping.clone())
            .expect("request");
        let response = streamable_http_service(Arc::clone(&exec))
            .handle(request)
            .await;
        assert_eq!(response.status(), expected, "{method} {accept}");
    }
}
