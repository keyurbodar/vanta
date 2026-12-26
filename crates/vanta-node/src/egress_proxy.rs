mod upstream;

pub use upstream::UpstreamProxy;

use crate::egress::EgressGate;
use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::http::uri::Authority;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode, Uri};
use hyper_util::rt::{TokioIo, TokioTimer};
use parking_lot::Mutex;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::task::{JoinHandle, JoinSet};
use vanta_proto::{ErrorCode, VantaError};

const DIAL_TIMEOUT: Duration = Duration::from_secs(15);
const HTTP_PORT: u16 = 80;
const ACCEPT_RETRY: Duration = Duration::from_millis(50);

type Body = BoxBody<Bytes, hyper::Error>;

struct Route {
    gate: Arc<EgressGate>,
    upstream: Option<UpstreamProxy>,
}

pub struct EgressProxy {
    addr: SocketAddr,
    route: Arc<Route>,

    listener: Mutex<Option<std::net::TcpListener>>,
    server: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for EgressProxy {
    fn drop(&mut self) {
        if let Some(server) = self.server.lock().take() {
            server.abort();
        }
    }
}

fn io_error(what: &str, error: &std::io::Error) -> VantaError {
    VantaError::with_detail(ErrorCode::TransportFailed, what, error.to_string())
}

impl EgressProxy {
    pub fn bind(gate: Arc<EgressGate>) -> Result<Self, VantaError> {
        Self::bind_route(Route {
            gate,
            upstream: None,
        })
    }

    pub fn bind_via(gate: Arc<EgressGate>, upstream: UpstreamProxy) -> Result<Self, VantaError> {
        Self::bind_route(Route {
            gate,
            upstream: Some(upstream),
        })
    }

    fn bind_route(route: Route) -> Result<Self, VantaError> {
        let bound = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).and_then(|listener| {
            listener.set_nonblocking(true)?;
            Ok((listener.local_addr()?, listener))
        });
        let (addr, listener) =
            bound.map_err(|error| io_error("cannot bind the egress proxy", &error))?;
        Ok(Self {
            addr,
            route: Arc::new(route),
            listener: Mutex::new(Some(listener)),
            server: Mutex::new(None),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn start(&self) -> Result<(), VantaError> {
        let Some(listener) = self.listener.lock().take() else {
            return Ok(());
        };
        let listener = tokio::net::TcpListener::from_std(listener)
            .map_err(|error| io_error("cannot start the egress proxy", &error))?;
        let route = Arc::clone(&self.route);
        let server = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => match accepted {
                        Ok((stream, _)) => {
                            connections.spawn(serve(stream, Arc::clone(&route)));
                        }
                        Err(error) => {
                            tracing::warn!(%error, "egress proxy could not accept");
                            tokio::time::sleep(ACCEPT_RETRY).await;
                        }
                    },
                    Some(_) = connections.join_next() => {}
                }
            }
        });
        *self.server.lock() = Some(server);
        Ok(())
    }
}

struct Tunnel {
    client: hyper::upgrade::OnUpgrade,
    upstream: TcpStream,
    passed: Vec<Passed>,
}

struct Passed {
    url: String,
    addr: SocketAddr,
}

async fn serve(stream: TcpStream, route: Arc<Route>) {
    let _ = stream.set_nodelay(true);
    let tunnel = Arc::new(Mutex::new(None));
    let service = service_fn(|request| {
        let (route, tunnel) = (Arc::clone(&route), Arc::clone(&tunnel));
        async move {
            if request.method() == Method::CONNECT {
                Ok(connect(request, &route, &tunnel).await)
            } else {
                forward(request, &route).await
            }
        }
    });
    let served = hyper::server::conn::http1::Builder::new()
        .preserve_header_case(true)
        .timer(TokioTimer::new())
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades()
        .await;
    if let Err(error) = served {
        tracing::debug!(%error, "egress proxy connection ended");
    }
    let tunnel = tunnel.lock().take();
    if let Some(tunnel) = tunnel {
        carry(tunnel, &route.gate).await;
    }
}

async fn carry(tunnel: Tunnel, gate: &EgressGate) {
    let Ok(client) = tunnel.client.await else {
        return;
    };
    let mut client = TokioIo::new(client);
    let mut upstream = tunnel.upstream;
    let mut changes = gate.subscribe_changes();
    let revoked = async {
        let allowed = |passed: &Passed| gate.still_allows(&passed.url, passed.addr);
        while tunnel.passed.iter().all(allowed) {
            if changes.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    };
    tokio::select! {
        _ = tokio::io::copy_bidirectional(&mut client, &mut upstream) => {}
        () = revoked => {
            let url = tunnel.passed.first().map(|passed| passed.url.as_str());
            tracing::info!(url, "egress policy closed a connection");
        },
    }
    let _ = upstream.shutdown().await;
}

fn answer(status: StatusCode, message: &str) -> Response<Body> {
    let body = Full::new(Bytes::from(message.to_owned())).map_err(|never| match never {});
    let mut response = Response::new(body.boxed());
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

fn refusal(error: &VantaError) -> Response<Body> {
    let status = match error.code {
        ErrorCode::InvalidArgument => StatusCode::BAD_REQUEST,
        ErrorCode::SsrfBlocked | ErrorCode::PolicyDenied => StatusCode::FORBIDDEN,
        ErrorCode::Timeout => StatusCode::GATEWAY_TIMEOUT,
        _ => StatusCode::BAD_GATEWAY,
    };
    answer(status, &error.message)
}

fn too_slow<T>(_: T) -> VantaError {
    VantaError::new(ErrorCode::Timeout, "the destination did not answer")
}

async fn dial_pinned(pinned: &[SocketAddr]) -> Result<(TcpStream, SocketAddr), VantaError> {
    let stream = tokio::time::timeout(DIAL_TIMEOUT, TcpStream::connect(pinned))
        .await
        .map_err(too_slow)?
        .map_err(|error| io_error("cannot reach the destination", &error))?;
    let _ = stream.set_nodelay(true);
    let addr = stream
        .peer_addr()
        .map_err(|error| io_error("cannot reach the destination", &error))?;
    Ok((stream, addr))
}

async fn dial(
    route: &Route,
    target: &Authority,
    tunnel: bool,
) -> Result<(TcpStream, Vec<Passed>), VantaError> {
    let url = format!("http://{target}/");
    let pinned = route.gate.pin_destination(&url).await?;
    let Some(upstream) = &route.upstream else {
        let (stream, addr) = dial_pinned(&pinned).await?;
        return Ok((stream, vec![Passed { url, addr }]));
    };
    let addr = *pinned
        .first()
        .ok_or_else(|| VantaError::new(ErrorCode::NotFound, "the destination has no address"))?;
    let mut passed = vec![Passed { url, addr }];
    let url = upstream.policy_url();
    let pinned = route.gate.pin_destination(&url).await?;
    let (mut stream, addr) = dial_pinned(&pinned).await?;
    passed.push(Passed { url, addr });
    if tunnel || !upstream.takes_requests() {
        let opened = upstream.open_tunnel(&mut stream, target, HTTP_PORT);
        tokio::time::timeout(DIAL_TIMEOUT, opened)
            .await
            .map_err(too_slow)??;
    }
    Ok((stream, passed))
}

fn bare(authority: &Authority) -> Result<Authority, VantaError> {
    let host = authority.as_str().rsplit('@').next().unwrap_or_default();
    host.parse()
        .map_err(|_| VantaError::new(ErrorCode::InvalidArgument, "malformed destination"))
}

async fn connect(
    mut request: Request<Incoming>,
    route: &Route,
    tunnel: &Mutex<Option<Tunnel>>,
) -> Response<Body> {
    let Some(authority) = request.uri().authority().filter(|a| a.port().is_some()) else {
        return answer(StatusCode::BAD_REQUEST, "CONNECT needs host:port");
    };
    let target = match bare(authority) {
        Ok(target) => target,
        Err(error) => return refusal(&error),
    };
    match dial(route, &target, true).await {
        Ok((upstream, passed)) => {
            *tunnel.lock() = Some(Tunnel {
                client: hyper::upgrade::on(&mut request),
                upstream,
                passed,
            });
            answer(StatusCode::OK, "")
        }
        Err(error) => {
            tracing::debug!(%target, %error, "egress proxy refused a tunnel");
            refusal(&error)
        }
    }
}

fn strip_hop_headers(headers: &mut HeaderMap) {
    let named: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| name.trim().parse().ok())
        .collect();
    for name in named {
        headers.remove(name);
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-connection",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "upgrade",
    ] {
        headers.remove(name);
    }
}

fn upstream_failed(error: impl std::fmt::Display) -> VantaError {
    VantaError::with_detail(
        ErrorCode::TransportFailed,
        "the destination did not answer properly",
        error.to_string(),
    )
}

async fn forward(
    mut request: Request<Incoming>,
    route: &Route,
) -> Result<Response<Body>, VantaError> {
    let uri = request.uri();
    let Some(authority) = uri
        .authority()
        .filter(|_| uri.scheme_str() == Some("http"))
        .cloned()
    else {
        return Ok(answer(StatusCode::BAD_REQUEST, "not a proxy request"));
    };
    let target = bare(&authority)?;
    let upstream = match dial(route, &target, false).await {
        Ok((upstream, _)) => upstream,
        Err(error) if matches!(error.code, ErrorCode::SsrfBlocked | ErrorCode::PolicyDenied) => {
            return Ok(refusal(&error));
        }
        Err(error) => return Err(error),
    };
    let path = uri.path_and_query().map_or("/", |path| path.as_str());
    let next = route.upstream.as_ref().filter(|up| up.takes_requests());
    let uri = match next {
        Some(_) => format!("http://{target}{path}"),
        None => path.to_owned(),
    };
    *request.uri_mut() = uri.parse::<Uri>().map_err(upstream_failed)?;
    strip_hop_headers(request.headers_mut());

    request.headers_mut().insert(
        header::HOST,
        HeaderValue::from_str(target.as_str()).map_err(upstream_failed)?,
    );
    if let Some(authorization) = next
        .map(UpstreamProxy::authorization)
        .transpose()?
        .flatten()
    {
        let headers = request.headers_mut();
        headers.insert(header::PROXY_AUTHORIZATION, authorization);
    }

    let (mut sender, connection) = hyper::client::conn::http1::Builder::new()
        .preserve_header_case(true)
        .handshake(TokioIo::new(upstream))
        .await
        .map_err(upstream_failed)?;

    tokio::spawn(async move {
        if let Err(error) = connection.await {
            tracing::debug!(%error, "egress proxy upstream ended");
        }
    });
    let mut response = sender
        .send_request(request)
        .await
        .map_err(upstream_failed)?;
    if next.is_some() && response.status() == StatusCode::PROXY_AUTHENTICATION_REQUIRED {
        return Err(upstream_failed(
            "the session's proxy wants other credentials",
        ));
    }
    strip_hop_headers(response.headers_mut());
    Ok(response.map(BodyExt::boxed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;
    use vanta_policy::{EgressConfig, NetworkEgressPolicy};

    fn proxy(config: EgressConfig) -> (EgressProxy, Arc<EgressGate>) {
        let gate = Arc::new(EgressGate::new(&config).unwrap());
        let proxy = EgressProxy::bind(Arc::clone(&gate)).unwrap();
        proxy.start().unwrap();
        (proxy, gate)
    }

    fn open() -> EgressConfig {
        EgressConfig {
            allow_private_networks: true,
            ..EgressConfig::default()
        }
    }

    async fn send(proxy: &EgressProxy, request: &str) -> TcpStream {
        let mut stream = TcpStream::connect(proxy.addr()).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        stream
    }

    async fn status(stream: &mut TcpStream) -> String {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            match stream.read_u8().await {
                Ok(byte) => head.push(byte),
                Err(_) => break,
            }
        }
        let head = String::from_utf8(head).unwrap();
        head.split(' ').nth(1).unwrap_or("closed").to_owned()
    }

    #[tokio::test]
    async fn private_destinations_are_never_dialled_under_the_strict_policy() {
        let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = target.local_addr().unwrap().port();
        let (proxy, _) = proxy(EgressConfig::default());
        for host in [
            "127.0.0.1",
            "localhost",
            "2130706433",
            "[::1]",
            "[::ffff:127.0.0.1]",
            "10.0.0.1",
            "169.254.169.254",
        ] {
            let connect = format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n\r\n");
            let refused = status(&mut send(&proxy, &connect).await).await;
            assert_eq!(refused, "403", "CONNECT {host}");

            let get = format!("GET http://{host}:{port}/x HTTP/1.1\r\nHost: example.com\r\n\r\n");
            let refused = status(&mut send(&proxy, &get).await).await;
            assert_eq!(refused, "403", "GET {host}");
        }
        for malformed in [
            "GET /x HTTP/1.1\r\nHost: a\r\n\r\n",
            "CONNECT a HTTP/1.1\r\n\r\n",
        ] {
            assert_eq!(status(&mut send(&proxy, malformed).await).await, "400");
        }
        let dialled = tokio::time::timeout(Duration::from_millis(100), target.accept()).await;
        assert!(dialled.is_err(), "the proxy dialled a private address");
    }

    #[tokio::test]
    async fn requests_are_rewritten_for_the_checked_host_alone() {
        let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = target.local_addr().unwrap();
        let (proxy, _) = proxy(open());
        let request = format!(
            "POST http://{addr}/a?b HTTP/1.1\r\nHost: other.test\r\nX-Hop: 1\r\nX-End: 2\r\n\
             Connection: X-Hop\r\nProxy-Connection: keep-alive\r\nContent-Length: 2\r\n\r\nhi"
        );
        let mut client = send(&proxy, &request).await;
        let (mut upstream, _) = target.accept().await.unwrap();
        let mut seen = Vec::new();
        while !seen.ends_with(b"\r\n\r\nhi") {
            seen.push(upstream.read_u8().await.unwrap());
        }
        let seen = String::from_utf8(seen).unwrap().to_ascii_lowercase();
        assert!(seen.starts_with("post /a?b http/1.1\r\n"), "{seen}");
        assert!(seen.contains(&format!("host: {addr}\r\n")), "{seen}");
        assert!(seen.contains("x-end: 2"), "{seen}");
        for gone in ["x-hop", "proxy-connection", "other.test"] {
            assert!(!seen.contains(gone), "{gone} in {seen}");
        }
        upstream
            .write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        assert_eq!(status(&mut client).await, "201");

        drop((upstream, target));
        let get = format!("GET http://{addr}/ HTTP/1.1\r\nHost: {addr}\r\n\r\n");
        assert_eq!(status(&mut send(&proxy, &get).await).await, "closed");
    }

    #[tokio::test]
    async fn a_tightened_policy_cuts_open_tunnels() {
        let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = target.local_addr().unwrap();
        let (proxy, gate) = proxy(open());
        let connect = format!("CONNECT {addr} HTTP/1.1\r\nHost: {addr}\r\n\r\n");
        let mut client = send(&proxy, &connect).await;
        assert_eq!(status(&mut client).await, "200");
        let (mut upstream, _) = target.accept().await.unwrap();
        client.write_all(b"ping").await.unwrap();
        let mut ping = [0; 4];
        upstream.read_exact(&mut ping).await.unwrap();
        upstream.write_all(b"pong").await.unwrap();
        client.read_exact(&mut ping).await.unwrap();
        assert_eq!(&ping, b"pong");

        gate.set_network_policy(NetworkEgressPolicy { filtered: true });
        let ended = tokio::time::timeout(Duration::from_secs(5), client.read(&mut ping)).await;
        assert!(matches!(ended, Ok(Ok(0) | Err(_))), "{ended:?}");
    }

    fn via(config: EgressConfig, upstream: &str) -> EgressProxy {
        let gate = Arc::new(EgressGate::new(&config).unwrap());
        let upstream = UpstreamProxy::parse(upstream).unwrap();
        let proxy = EgressProxy::bind_via(gate, upstream).unwrap();
        proxy.start().unwrap();
        proxy
    }

    async fn head(upstream: &TcpListener) -> (TcpStream, String) {
        let (mut stream, _) = upstream.accept().await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(stream.read_u8().await.unwrap());
        }
        (stream, String::from_utf8(head).unwrap())
    }

    const LOGIN: &str = "Basic dTpwdw==";

    #[tokio::test]
    async fn an_upstream_http_proxy_gets_what_the_allowlist_passes_and_nothing_else() {
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = upstream.local_addr().unwrap().port();
        let proxy = via(
            EgressConfig {
                allow: Some(vec!["127.0.0.1".into()]),
                ..open()
            },
            &format!("http://u:pw@127.0.0.1:{port}"),
        );
        for request in [
            "CONNECT 127.0.0.2:443 HTTP/1.1\r\nHost: 127.0.0.1:443\r\n\r\n",
            "GET http://127.0.0.2/ HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            "CONNECT 2130706434:443 HTTP/1.1\r\nHost: a\r\n\r\n",
        ] {
            assert_eq!(status(&mut send(&proxy, request).await).await, "403");
        }
        let asked = tokio::time::timeout(Duration::from_millis(100), upstream.accept()).await;
        assert!(asked.is_err(), "the upstream heard of a forbidden host");

        let connect = "CONNECT 127.0.0.1:7 HTTP/1.1\r\nHost: x\r\n\r\n";
        let mut client = send(&proxy, connect).await;
        let (mut stream, seen) = head(&upstream).await;
        assert!(
            seen.starts_with("CONNECT 127.0.0.1:7 HTTP/1.1\r\n"),
            "{seen}"
        );
        assert!(seen.contains(&format!("Proxy-Authorization: {LOGIN}\r\n")));

        stream
            .write_all(b"HTTP/1.1 200 Connection established\r\n\r\nhello")
            .await
            .unwrap();
        assert_eq!(status(&mut client).await, "200");
        let mut hello = [0; 5];
        client.read_exact(&mut hello).await.unwrap();
        assert_eq!(&hello, b"hello");

        let mut client = send(&proxy, connect).await;
        let (mut stream, _) = head(&upstream).await;
        stream
            .write_all(b"HTTP/1.1 407 no u:pw\r\n\r\n")
            .await
            .unwrap();
        let mut answer = vec![0; 512];
        let length = client.read(&mut answer).await.unwrap();
        let answer = String::from_utf8_lossy(&answer[..length]);
        assert!(answer.starts_with("HTTP/1.1 502"), "{answer}");
        assert!(!answer.contains("pw"), "{answer}");

        let get = "GET http://127.0.0.1:7/a?b HTTP/1.1\r\nHost: x\r\nProxy-Authorization: Basic eA==\r\n\r\n";
        let mut client = send(&proxy, get).await;
        let (mut stream, seen) = head(&upstream).await;
        assert!(
            seen.starts_with("GET http://127.0.0.1:7/a?b HTTP/1.1\r\n"),
            "{seen}"
        );
        let seen = seen.to_ascii_lowercase();
        assert_eq!(seen.matches("proxy-authorization").count(), 1, "{seen}");
        assert!(seen.contains(&LOGIN.to_ascii_lowercase()), "{seen}");
        stream
            .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
            .await
            .unwrap();
        assert_eq!(status(&mut client).await, "204");
    }

    #[tokio::test]
    async fn an_upstream_socks_proxy_is_logged_into_and_told_the_name() {
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = upstream.local_addr().unwrap().port();
        let proxy = via(open(), &format!("socks5://u:pw@127.0.0.1:{port}"));
        let mut client = send(
            &proxy,
            "GET http://localhost:81/a HTTP/1.1\r\nHost: x\r\n\r\n",
        )
        .await;
        let (mut stream, _) = upstream.accept().await.unwrap();
        let mut expect = async |wanted: &[u8], answer: &[u8]| {
            let mut seen = vec![0; wanted.len()];
            stream.read_exact(&mut seen).await.unwrap();
            assert_eq!(seen, wanted);
            stream.write_all(answer).await.unwrap();
        };
        expect(&[5, 2, 0, 2], &[5, 2]).await;
        expect(b"\x01\x01u\x02pw", &[1, 0]).await;
        expect(
            b"\x05\x01\x00\x03\x09localhost\x00\x51",
            &[5, 0, 0, 1, 0, 0, 0, 0, 0, 0],
        )
        .await;
        expect(b"GET /a HTTP/1.1\r\n", b"HTTP/1.1 204 No Content\r\n\r\n").await;
        assert_eq!(status(&mut client).await, "204");
    }
}
