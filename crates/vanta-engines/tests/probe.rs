use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use vanta_engines::{ProbeConfig, fetch_cdp_version, wait_for_bidi, wait_for_cdp};
use vanta_proto::ErrorCode;

const GOOD: &str = r#"{"Browser":"Chrome/143.0.1","Protocol-Version":"1.3","User-Agent":"UA","V8-Version":"14","webSocketDebuggerUrl":"ws://127.0.0.1:9222/devtools/browser/abc"}"#;

fn quick() -> ProbeConfig {
    ProbeConfig {
        timeout: Duration::from_millis(400),
        attempt_timeout: Duration::from_millis(100),
        initial_backoff: Duration::from_millis(5),
        max_backoff: Duration::from_millis(20),
    }
}

fn ok(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

async fn read_head(stream: &mut TcpStream) -> String {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.unwrap());
    }
    String::from_utf8(head).unwrap()
}

async fn serve(responses: Vec<String>) -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    tokio::spawn(async move {
        let mut open = Vec::new();
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let hit = counter.fetch_add(1, Ordering::SeqCst);
            let head = read_head(&mut stream).await;
            assert!(head.starts_with("GET /json/version HTTP/1.1\r\n"));
            assert!(head.contains(&format!("Host: {addr}\r\n")));
            let response = &responses[hit.min(responses.len() - 1)];

            let (first, second) = response.split_at(response.len() / 2);
            stream.write_all(first.as_bytes()).await.unwrap();
            tokio::time::sleep(Duration::from_millis(2)).await;
            stream.write_all(second.as_bytes()).await.unwrap();
            open.push(stream);
        }
    });
    (addr, hits)
}

#[tokio::test]
async fn extracts_version_and_websocket_url() {
    let (addr, _) = serve(vec![ok(GOOD)]).await;
    let version = wait_for_cdp(addr, &quick()).await.unwrap();
    assert_eq!(version.browser, "Chrome/143.0.1");
    assert_eq!(version.protocol_version.as_deref(), Some("1.3"));
    assert_eq!(version.user_agent.as_deref(), Some("UA"));
    assert_eq!(
        version.web_socket_debugger_url,
        "ws://127.0.0.1:9222/devtools/browser/abc"
    );
}

#[tokio::test]
async fn reads_chunked_bodies() {
    let (left, right) = GOOD.split_at(40);
    let body = format!(
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{left}\r\n{:X};x=y\r\n{right}\r\n0\r\n\r\n",
        left.len(),
        right.len()
    );
    let (addr, _) = serve(vec![body]).await;
    assert_eq!(
        fetch_cdp_version(addr).await.unwrap().browser,
        "Chrome/143.0.1"
    );
}

#[tokio::test]
async fn keeps_asking_until_the_browser_answers() {
    let (addr, hits) = serve(vec![
        "HTTP/1.1 503 Busy\r\nContent-Length: 0\r\n\r\n".into(),
        ok("{}"),
        String::new(),
        ok(GOOD),
    ])
    .await;
    wait_for_cdp(addr, &quick()).await.unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn an_open_port_that_is_not_cdp_is_never_ready() {
    let bodies = [
        String::new(),
        "SSH-2.0-OpenSSH_9.6\r\n\r\n".into(),
        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".into(),
        ok("<html>hello</html>"),
        ok(r#"{"Browser":"Chrome/1"}"#),
        ok(r#"{"Browser":"","webSocketDebuggerUrl":"ws://a/b"}"#),
        ok(r#"{"Browser":"Chrome/1","webSocketDebuggerUrl":""}"#),
        "HTTP/1.1 200 OK\r\nContent-Length: 99999999999\r\n\r\n".into(),
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\n".into(),
    ];
    for body in bodies {
        let (addr, _) = serve(vec![body.clone()]).await;
        let started = Instant::now();
        let error = wait_for_cdp(addr, &quick()).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::Timeout, "{body}");
        assert!(error.detail.is_some_and(|detail| !detail.is_empty()));
        assert!(started.elapsed() < Duration::from_secs(2), "unbounded wait");
    }
}

#[tokio::test]
async fn refused_connections_time_out_with_the_cause() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let error = wait_for_cdp(addr, &quick()).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Timeout);
    assert!(error.detail.unwrap().contains("connect"));
}

async fn serve_bidi(ready: bool) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let head = read_head(&mut stream).await;
            assert!(head.starts_with("GET /session HTTP/1.1\r\n"));
            assert!(head.contains("Upgrade: websocket\r\n"));
            stream
                .write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n")
                .await
                .unwrap();
            assert_eq!(stream.read_u8().await.unwrap(), 0x81);
            let length = stream.read_u8().await.unwrap();
            assert_ne!(length & 0x80, 0, "client frames must be masked");
            let mut mask = [0; 4];
            stream.read_exact(&mut mask).await.unwrap();
            let mut payload = vec![0; usize::from(length & 0x7f)];
            stream.read_exact(&mut payload).await.unwrap();
            for (at, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[at % 4];
            }
            let command: serde_json::Value = serde_json::from_slice(&payload).unwrap();
            assert_eq!(command["method"], "session.status");

            let answer = format!(
                r#"{{"type":"success","id":{},"result":{{"ready":{ready},"message":"{}"}}}}"#,
                command["id"],
                "m".repeat(200)
            );
            let (first, second) = answer.split_at(150);
            let mut frames = vec![0x89, 0, 0x81, 14];
            frames.extend(br#"{"type":"evt"}"#);
            frames.extend([0x01, 126, 0, 150]);
            frames.extend(first.as_bytes());
            frames.extend([0x80, u8::try_from(second.len()).unwrap()]);
            frames.extend(second.as_bytes());
            stream.write_all(&frames).await.unwrap();
            let _ = stream.read_u8().await;
        }
    });
    addr
}

#[tokio::test]
async fn bidi_is_ready_only_when_session_status_says_so() {
    let addr = serve_bidi(true).await;
    assert_eq!(
        wait_for_bidi(addr, &quick()).await.unwrap(),
        format!("ws://{addr}/session")
    );
    let addr = serve_bidi(false).await;
    let error = wait_for_bidi(addr, &quick()).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Timeout);
    assert!(error.detail.unwrap().contains("not accepting"));
}
