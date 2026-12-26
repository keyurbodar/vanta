#![allow(dead_code)]

use serde_json::Value;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use vanta_engines::EngineLocator;
use vanta_node::{NodeConfig, NodeRuntime};
use vanta_policy::EgressConfig;
use vanta_proto::{CommandRequest, EngineKind, VantaError};

const PLAYWRIGHT_CHROME: &str = "/usr/bin/google-chrome-stable";

pub fn chrome_binary() -> Option<PathBuf> {
    let found = std::env::var_os("VANTA_CHROME_BIN")
        .map(PathBuf::from)
        .into_iter()
        .chain([PathBuf::from(PLAYWRIGHT_CHROME)])
        .find(|path| path.is_file());
    if found.is_none() {
        eprintln!("skipping: no Chrome at VANTA_CHROME_BIN or {PLAYWRIGHT_CHROME}");
    }
    found
}

pub fn node_config(chrome: PathBuf, jail: &TempDir) -> NodeConfig {
    NodeConfig {
        node_name: "test-node".to_owned(),
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        jail_root: jail.path().to_path_buf(),
        egress_config: EgressConfig {
            allow_private_networks: true,
            ..EgressConfig::default()
        },
        engine_locator: Some(EngineLocator::new(vec![]).with_override(EngineKind::Chrome, chrome)),
        no_sandbox: true,
        ..NodeConfig::default()
    }
}

pub struct Driver {
    pub runtime: NodeRuntime,
    pub session: String,
    pub timeout_ms: u64,
}

impl Driver {
    pub fn new(runtime: &NodeRuntime, session: &str) -> Self {
        Self {
            runtime: runtime.clone(),
            session: session.to_owned(),
            timeout_ms: 15_000,
        }
    }

    pub async fn run(&self, command: &str, args: Value) -> Result<Value, VantaError> {
        let response = self
            .runtime
            .execute_command(CommandRequest {
                session_id: Some(self.session.clone()),
                command: command.to_owned(),
                args_json: args.to_string(),
                timeout_ms: self.timeout_ms,
            })
            .await;
        match response.error {
            Some(error) => Err(error),
            None => Ok(serde_json::from_str(&response.data_json).expect("command output")),
        }
    }

    #[track_caller]
    pub fn ok(&self, command: &str, args: Value) -> impl Future<Output = Value> {
        let caller = std::panic::Location::caller();
        async move {
            let shown = args.to_string();
            match self.run(command, args).await {
                Ok(value) => value,
                Err(error) => panic!("{caller}: {command} {shown} failed: {error:?}"),
            }
        }
    }

    pub async fn eval(&self, script: &str) -> Value {
        self.ok("eval", serde_json::json!({ "script": script }))
            .await["value"]
            .take()
    }
}

pub struct Site {
    pub addr: SocketAddr,
    requests: Arc<Mutex<Vec<String>>>,
}

type Page = (&'static str, &'static str, String);

impl Site {
    pub async fn start(pages: Vec<Page>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind site");
        let addr = listener.local_addr().expect("site address");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        let pages = Arc::new(pages);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let (log, pages) = (Arc::clone(&log), Arc::clone(&pages));
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut chunk = [0u8; 4096];
                    while !request.windows(4).any(|end| end == b"\r\n\r\n") {
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => request.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let request = String::from_utf8_lossy(&request).into_owned();
                    let target = request.split(' ').nth(1).unwrap_or("/").to_owned();
                    log.lock().expect("request log").push(request);
                    let path = target.split('?').next().unwrap_or("/");
                    let page = pages.iter().find(|(known, _, _)| *known == path);
                    let response = match page {
                        Some((_, to, body)) if body.is_empty() && to.starts_with("http") => {
                            format!("HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        }
                        Some((_, kind, body)) => format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        ),
                        None => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned(),
                    };
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        Self { addr, requests }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    pub fn requests_for(&self, path: &str) -> Vec<String> {
        let wanted = |request: &&String| {
            request
                .split(' ')
                .nth(1)
                .is_some_and(|target| target.split('?').next() == Some(path))
        };
        let requests = self.requests.lock().expect("request log");
        requests.iter().filter(wanted).cloned().collect()
    }

    pub fn requests_targeting(&self, needle: &str) -> Vec<String> {
        let requests = self.requests.lock().expect("request log");
        requests
            .iter()
            .filter(|request| {
                request
                    .split(' ')
                    .nth(1)
                    .is_some_and(|target| target.contains(needle))
            })
            .cloned()
            .collect()
    }

    pub fn request_count(&self) -> usize {
        self.requests.lock().expect("request log").len()
    }
}

#[track_caller]
pub fn eventually(what: &str, mut check: impl FnMut() -> bool) -> impl Future<Output = ()> {
    let caller = std::panic::Location::caller();
    async move {
        for _ in 0..250 {
            if check() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{caller}: {what} did not happen");
    }
}

pub async fn handshake(url: &str, origin: Option<&str>) -> u16 {
    use tokio_tungstenite::tungstenite::{Error, client::IntoClientRequest};
    let mut request = url.into_client_request().expect("WebSocket URL");
    if let Some(origin) = origin {
        let origin = origin.parse().expect("origin header");
        request.headers_mut().insert("Origin", origin);
    }
    match tokio_tungstenite::connect_async(request).await {
        Ok((_, answer)) => answer.status().as_u16(),
        Err(Error::Http(answer)) => answer.status().as_u16(),
        Err(error) => panic!("{url}: {error}"),
    }
}

pub async fn peek(runtime: &NodeRuntime, session: &str, expression: &str) -> Value {
    let view = runtime.browsers().view(session).expect("running session");
    let tab = view.active_tab.borrow().clone();
    let params = serde_json::json!({ "expression": expression, "returnByValue": true });
    let answer = view
        .transport
        .call(
            "Runtime.evaluate",
            Some(&params.to_string()),
            tab.as_deref(),
            5_000,
        )
        .await
        .expect("evaluation");
    let mut answer: Value = serde_json::from_str(&answer).expect("CDP answer");
    answer["result"]["value"].take()
}
