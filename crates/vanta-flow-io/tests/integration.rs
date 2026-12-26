use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use vanta_flow_core::{FLOW_SPEC_VERSION, FlowHeader, FlowParam, FlowSpec, FlowStep};
use vanta_flow_io::{FetchRequest, FlowReplayOptions, FlowReplayOutcome, Tier0Client, replay_flow};
use vanta_policy::{EgressConfig, EgressPolicy};
use vanta_proto::ErrorCode;

struct TestRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: String,
}

struct TestResponse {
    status_line: &'static str,
    headers: Vec<(String, String)>,
    body: String,
}

impl TestResponse {
    fn ok(body: impl Into<String>) -> Self {
        Self {
            status_line: "200 OK",
            headers: vec![("Content-Type".into(), "text/plain; charset=utf-8".into())],
            body: body.into(),
        }
    }

    fn redirect(status_line: &'static str, location: impl Into<String>) -> Self {
        Self {
            status_line,
            headers: vec![("Location".into(), location.into())],
            body: String::new(),
        }
    }

    fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

async fn spawn_http_server<F>(handler: F) -> SocketAddr
where
    F: Fn(TestRequest) -> TestResponse + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("listener addr");
    let handler = Arc::new(handler);

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let mut header_end = None;
                let mut content_length = 0usize;

                loop {
                    let n = match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    raw.extend_from_slice(&buf[..n]);

                    if header_end.is_none()
                        && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let head = String::from_utf8_lossy(&raw[..pos]);
                        for line in head.lines().skip(1) {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_length = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }

                    if let Some(end) = header_end
                        && raw.len() >= end + content_length
                    {
                        break;
                    }
                }

                let end = header_end.unwrap_or(raw.len());
                let head_str = String::from_utf8_lossy(&raw[..end]);
                let mut lines = head_str.lines();
                let request_line = lines.next().unwrap_or("");
                let mut parts = request_line.split_whitespace();
                let method = parts.next().unwrap_or("GET").to_string();
                let path = parts.next().unwrap_or("/").to_string();

                let mut headers = BTreeMap::new();
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                    }
                }

                let body = String::from_utf8_lossy(&raw[end..end + content_length]).into_owned();

                let resp = handler(TestRequest {
                    method,
                    path,
                    headers,
                    body,
                });

                let mut wire = format!(
                    "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    resp.status_line,
                    resp.body.len()
                );
                for (k, v) in resp.headers {
                    wire.push_str(&format!("{k}: {v}\r\n"));
                }
                wire.push_str("\r\n");
                wire.push_str(&resp.body);

                let _ = stream.write_all(wire.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    addr
}

fn loopback_policy() -> EgressPolicy {
    EgressPolicy::new(&EgressConfig {
        allow: None,
        block: Vec::new(),
        allow_private_networks: true,
        allow_metadata: false,
    })
    .expect("valid loopback policy")
}

#[tokio::test]
async fn direct_fetch_succeeds_and_follows_safe_redirects() {
    let addr = spawn_http_server(|req| match req.path.as_str() {
        "/start" => TestResponse::redirect("302 Found", "/hop-2")
            .with_header("Set-Cookie", "hop_cookie=abc123; Path=/"),
        "/hop-2" => TestResponse::redirect("301 Moved Permanently", "/final"),
        "/final" => {
            let ua = req.headers.get("user-agent").cloned().unwrap_or_default();
            let cookie = req.headers.get("cookie").cloned().unwrap_or_default();
            let sec_fetch = req
                .headers
                .get("sec-fetch-mode")
                .cloned()
                .unwrap_or_default();
            TestResponse::ok(format!("ua={ua}|cookie={cookie}|sec={sec_fetch}"))
        }
        _ => TestResponse {
            status_line: "404 Not Found",
            headers: Vec::new(),
            body: "not found".into(),
        },
    })
    .await;

    let client = Tier0Client::new(loopback_policy());
    let start_url = format!("http://{addr}/start");
    let resp = client
        .fetch(FetchRequest::get(&start_url))
        .await
        .expect("fetch should succeed");

    assert_eq!(resp.status, 200);
    assert_eq!(resp.final_url, format!("http://{addr}/final"));
    assert_eq!(
        resp.redirect_chain,
        vec![
            format!("http://{addr}/start"),
            format!("http://{addr}/hop-2"),
        ]
    );
    assert!(resp.body.contains("ua=Mozilla/5.0"));
    assert!(resp.body.contains("cookie=hop_cookie=abc123"));
    assert!(resp.body.contains("sec=navigate"));
}

#[tokio::test]
async fn default_policy_blocks_ssrf_to_loopback_and_metadata() {
    let client = Tier0Client::strict();

    let err_loopback = client
        .fetch(FetchRequest::get("http://127.0.0.1:8080/secret"))
        .await
        .expect_err("loopback must be blocked by default");
    assert_eq!(err_loopback.code, ErrorCode::SsrfBlocked);

    let err_metadata = client
        .fetch(FetchRequest::get(
            "http://169.254.169.254/latest/meta-data/",
        ))
        .await
        .expect_err("metadata IP must be blocked by default");
    assert_eq!(err_metadata.code, ErrorCode::SsrfBlocked);
}

#[tokio::test]
async fn redirect_from_allowed_host_to_metadata_is_blocked() {
    let addr = spawn_http_server(|_req| {
        TestResponse::redirect(
            "302 Found",
            "http://169.254.169.254/latest/meta-data/iam/security-credentials/",
        )
    })
    .await;

    let client = Tier0Client::new(loopback_policy());
    let err = client
        .fetch(FetchRequest::get(format!("http://{addr}/evil-redirect")))
        .await
        .expect_err("redirect to metadata must be blocked");

    assert_eq!(err.code, ErrorCode::SsrfBlocked);
}

#[tokio::test]
async fn redirect_limit_is_enforced() {
    let addr = spawn_http_server(|_req| TestResponse::redirect("302 Found", "/loop")).await;

    let client = Tier0Client::new(loopback_policy());
    let mut req = FetchRequest::get(format!("http://{addr}/loop"));
    req.max_redirects = 2;

    let err = client
        .fetch(req)
        .await
        .expect_err("infinite redirect loop must fail");
    assert_eq!(err.code, ErrorCode::LimitExceeded);
}

#[tokio::test]
async fn multistep_flow_replay_substitutes_params_and_preserves_cookies() {
    let addr = spawn_http_server(|req| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/login") => {
            assert_eq!(req.body, r#"{"user":"alice"}"#);
            assert_eq!(
                req.headers.get("x-api-key").map(String::as_str),
                Some("secret-key")
            );
            TestResponse::ok(r#"{"logged_in":true}"#)
                .with_header("Set-Cookie", "session_id=tok_999; Path=/; HttpOnly")
        }
        ("GET", "/search?q=rust%202024") => {
            assert_eq!(
                req.headers.get("cookie").map(String::as_str),
                Some("session_id=tok_999")
            );
            TestResponse::ok(r#"{"hits":["vanta"]}"#)
        }
        _ => TestResponse {
            status_line: "404 Not Found",
            headers: Vec::new(),
            body: format!("unexpected {} {}", req.method, req.path),
        },
    })
    .await;

    let origin = format!("http://{addr}");
    let spec = FlowSpec {
        version: FLOW_SPEC_VERSION,
        name: "login_and_search".into(),
        description: None,
        origin: Some(origin.clone()),
        params: vec![
            FlowParam {
                name: "username".into(),
                required: true,
                default_value: Some("alice".into()),
                description: None,
            },
            FlowParam {
                name: "query".into(),
                required: true,
                default_value: None,
                description: None,
            },
        ],
        steps: vec![
            FlowStep {
                id: "step_1".into(),
                method: "POST".into(),
                url_template: format!("{origin}/login"),
                headers: vec![FlowHeader::new("Content-Type", "application/json")],
                body_template: Some(r#"{"user":"{{username}}"}"#.into()),
                content_type: Some("application/json".into()),
                expected_status: Some(200),
            },
            FlowStep {
                id: "step_2".into(),
                method: "GET".into(),
                url_template: format!("{origin}/search?q={{{{query}}}}"),
                headers: Vec::new(),
                body_template: None,
                content_type: None,
                expected_status: Some(200),
            },
        ],
        stripped_telemetry_count: 0,
        redacted_credential_count: 0,
    };

    let mut params = BTreeMap::new();
    params.insert("query".into(), "rust 2024".into());

    let options = FlowReplayOptions {
        auth_headers: vec![FlowHeader::new("X-API-Key", "secret-key")],
        ..FlowReplayOptions::default()
    };

    let outcome = replay_flow(&spec, &params, &options, &loopback_policy())
        .await
        .expect("replay should succeed");

    match outcome {
        FlowReplayOutcome::Completed { steps, .. } => {
            assert_eq!(steps.len(), 2);
            assert_eq!(steps[0].step_index, 0);
            assert_eq!(steps[0].method, "POST");
            assert_eq!(steps[0].status, 200);
            assert_eq!(steps[0].body_preview, r#"{"logged_in":true}"#);

            assert_eq!(steps[1].step_index, 1);
            assert_eq!(steps[1].method, "GET");
            assert_eq!(steps[1].status, 200);
            assert_eq!(steps[1].body_preview, r#"{"hits":["vanta"]}"#);
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[tokio::test]
async fn localhost_dns_resolution_and_pinning_respects_policy() {
    let addr = spawn_http_server(|_req| TestResponse::ok("pinned-ok")).await;
    let url = format!("http://localhost:{}/ping", addr.port());

    let err = Tier0Client::strict()
        .fetch(FetchRequest::get(&url))
        .await
        .expect_err("localhost must be blocked by strict policy");
    assert_eq!(err.code, ErrorCode::SsrfBlocked);

    let resp = Tier0Client::new(loopback_policy())
        .fetch(FetchRequest::get(&url))
        .await
        .expect("localhost fetch should succeed with allow_private_networks");
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, "pinned-ok");
}

#[tokio::test]
async fn flow_replay_returns_escalation_required_on_401_and_403() {
    let addr = spawn_http_server(|req| match req.path.as_str() {
        "/public" => TestResponse::ok("ok"),
        "/needs-auth" => TestResponse {
            status_line: "401 Unauthorized",
            headers: Vec::new(),
            body: "login expired".into(),
        },
        "/forbidden" => TestResponse {
            status_line: "403 Forbidden",
            headers: vec![("cf-mitigated".into(), "challenge".into())],
            body: "<html>Just a moment...</html>".into(),
        },
        _ => TestResponse::ok("ok"),
    })
    .await;

    let origin = format!("http://{addr}");

    for (path, expected_status) in [("/needs-auth", 401u16), ("/forbidden", 403u16)] {
        let spec = FlowSpec {
            version: FLOW_SPEC_VERSION,
            name: "auth_check".into(),
            description: None,
            origin: Some(origin.clone()),
            params: Vec::new(),
            steps: vec![
                FlowStep {
                    id: "step_1".into(),
                    method: "GET".into(),
                    url_template: format!("{origin}/public"),
                    headers: Vec::new(),
                    body_template: None,
                    content_type: None,
                    expected_status: Some(200),
                },
                FlowStep {
                    id: "step_2".into(),
                    method: "GET".into(),
                    url_template: format!("{origin}{path}"),
                    headers: Vec::new(),
                    body_template: None,
                    content_type: None,
                    expected_status: Some(200),
                },
            ],
            stripped_telemetry_count: 0,
            redacted_credential_count: 0,
        };

        let outcome = replay_flow(
            &spec,
            &BTreeMap::new(),
            &FlowReplayOptions::default(),
            &loopback_policy(),
        )
        .await
        .expect("replay should return structured EscalationRequired, not Err");

        match outcome {
            FlowReplayOutcome::EscalationRequired {
                step_index,
                status,
                reason,
                completed_steps,
            } => {
                assert_eq!(step_index, 1);
                assert_eq!(status, expected_status);
                assert!(!reason.is_empty());
                assert_eq!(completed_steps.len(), 1);
                assert_eq!(completed_steps[0].step_index, 0);
                assert_eq!(completed_steps[0].status, 200);
            }
            other => panic!("expected EscalationRequired for {path}, got {other:?}"),
        }
    }
}

async fn spawn_header_echo_server() -> SocketAddr {
    spawn_http_server(|req| {
        let lines: Vec<String> = req
            .headers
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        TestResponse::ok(lines.join("\n"))
    })
    .await
}

fn get_step(url: String) -> FlowStep {
    FlowStep {
        id: "step".into(),
        method: "GET".into(),
        url_template: url,
        headers: Vec::new(),
        body_template: None,
        content_type: None,
        expected_status: Some(200),
    }
}

fn flow(origin: Option<String>, urls: Vec<String>) -> FlowSpec {
    FlowSpec {
        version: FLOW_SPEC_VERSION,
        name: "flow".into(),
        description: None,
        origin,
        params: Vec::new(),
        steps: urls.into_iter().map(get_step).collect(),
        stripped_telemetry_count: 0,
        redacted_credential_count: 0,
    }
}

async fn replay_bodies(spec: &FlowSpec, auth_headers: Vec<FlowHeader>) -> Vec<String> {
    let options = FlowReplayOptions {
        auth_headers,
        body_preview_chars: 8192,
        ..FlowReplayOptions::default()
    };
    match replay_flow(spec, &BTreeMap::new(), &options, &loopback_policy())
        .await
        .expect("replay should succeed")
    {
        FlowReplayOutcome::Completed { steps, .. } => {
            steps.into_iter().map(|step| step.body_preview).collect()
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[tokio::test]
async fn trailing_dot_hosts_are_checked_and_pinned_like_plain_hosts() {
    let addr = spawn_header_echo_server().await;
    let port = addr.port();

    for host in ["localhost", "localhost.", "LOCALHOST.", "127.0.0.1."] {
        let url = format!("http://{host}:{port}/");
        let err = Tier0Client::strict()
            .fetch(FetchRequest::get(&url))
            .await
            .expect_err("loopback must be blocked");
        assert_eq!(err.code, ErrorCode::SsrfBlocked, "{url}");

        let canonical = host.trim_end_matches('.').to_ascii_lowercase();
        let resp = Tier0Client::new(loopback_policy())
            .fetch(FetchRequest::get(&url))
            .await
            .expect("allowed by the loopback policy");
        assert_eq!(resp.final_url, format!("http://{canonical}:{port}/"));
        assert!(resp.body.contains(&format!("host={canonical}:{port}")));
    }

    let redirector = spawn_http_server(move |_req| {
        TestResponse::redirect("302 Found", format!("http://localhost.:{port}/hop"))
    })
    .await;
    let resp = Tier0Client::new(loopback_policy())
        .fetch(FetchRequest::get(format!("http://{redirector}/")))
        .await
        .expect("redirect");
    assert_eq!(resp.final_url, format!("http://localhost:{port}/hop"));

    let err = Tier0Client::new(loopback_policy())
        .fetch(FetchRequest::get(format!("http://localhost..:{port}/")))
        .await
        .expect_err("only one root dot is dropped, so this host would miss its pin");
    assert_eq!(err.code, ErrorCode::SsrfBlocked);
}

#[tokio::test]
async fn cross_origin_redirect_strips_every_credential_header() {
    let target = spawn_header_echo_server().await;
    let start = spawn_http_server(move |req| match req.path.as_str() {
        "/away" => {
            assert_eq!(
                req.headers.get("x-api-key").map(String::as_str),
                Some("LEAK-1")
            );
            TestResponse::redirect("307 Temporary Redirect", format!("http://{target}/"))
        }
        "/stay" => TestResponse::redirect("307 Temporary Redirect", "/end"),
        _ => TestResponse::ok(req.headers.get("x-api-key").cloned().unwrap_or_default()),
    })
    .await;

    let request = |path: &str| {
        let mut req = FetchRequest::get(format!("http://{start}{path}"));
        req.headers = vec![
            FlowHeader::new("X-Api-Key", "LEAK-1"),
            FlowHeader::new("X-CSRF-Token", "LEAK-2"),
            FlowHeader::new("Authorization", "Bearer LEAK-3"),
            FlowHeader::new("Cookie", "sid=LEAK-4"),
            FlowHeader::new("X-Session-Id", "LEAK-5"),
            FlowHeader::new("X-Custom", "kept"),
        ];
        req
    };
    let client = Tier0Client::new(loopback_policy());

    let away = client.fetch(request("/away")).await.expect("fetch");
    assert!(!away.body.contains("LEAK"), "{}", away.body);
    assert!(away.body.contains("x-custom=kept"));

    let stay = client.fetch(request("/stay")).await.expect("fetch");
    assert_eq!(stay.body, "LEAK-1");
}

#[tokio::test]
async fn third_party_steps_and_redirects_never_receive_auth_headers() {
    let third_party = spawn_header_echo_server().await;
    let first_party = spawn_http_server(move |req| match req.path.as_str() {
        "/away" => TestResponse::redirect("302 Found", format!("http://{third_party}/")),
        _ => TestResponse::ok(req.headers.get("x-tenant").cloned().unwrap_or_default()),
    })
    .await;
    let port = first_party.port();

    let auth = || {
        vec![
            FlowHeader::new("Authorization", "Bearer LEAK"),
            FlowHeader::new("X-Tenant", "LEAK"),
        ]
    };

    let spec = flow(
        Some(format!("http://{first_party}")),
        vec![
            format!("http://{first_party}/own"),
            format!("http://{third_party}/direct"),
            format!("http://{first_party}/away"),
            format!("http://localhost:{port}/own"),
        ],
    );
    let bodies = replay_bodies(&spec, auth()).await;
    assert_eq!(bodies[0], "LEAK");
    for body in &bodies[1..] {
        assert!(!body.contains("LEAK"), "{body}");
    }

    let spec = flow(None, vec![format!("http://{first_party}/own")]);
    assert_eq!(replay_bodies(&spec, auth()).await, [""]);
}
