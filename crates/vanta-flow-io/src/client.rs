use reqwest::cookie::Jar;
use reqwest::dns::{Name, Resolve, Resolving};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::redirect::Policy as RedirectPolicy;
use reqwest::{Client, Method};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use url::Url;
use vanta_flow_core::{FlowHeader, is_credential_header};
use vanta_policy::{EgressPolicy, EgressTarget};
use vanta_proto::{CookieEntry, ErrorCode, VantaError};

pub const DEFAULT_MAX_REDIRECTS: usize = 10;

pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;

pub const DEFAULT_MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36";

const DEFAULT_BROWSER_HEADERS: [(&str, &str); 6] = [
    ("user-agent", DEFAULT_USER_AGENT),
    (
        "accept",
        "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8",
    ),
    ("accept-language", "en-US,en;q=0.9"),
    ("sec-fetch-dest", "document"),
    ("sec-fetch-mode", "navigate"),
    ("sec-fetch-site", "none"),
];

const DEFAULT_SEC_FETCH_USER: (&str, &str) = ("sec-fetch-user", "?1");

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FetchRequest {
    pub url: String,
    pub method: String,
    pub headers: Vec<FlowHeader>,
    pub body: Option<String>,
    pub max_redirects: usize,
    pub timeout_ms: u64,
    pub cookies: Vec<CookieEntry>,
}

impl FetchRequest {
    pub fn get(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            method: "GET".to_string(),
            headers: Vec::new(),
            body: None,
            max_redirects: DEFAULT_MAX_REDIRECTS,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            cookies: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchResponse {
    pub final_url: String,
    pub status: u16,
    pub headers: Vec<FlowHeader>,
    pub body: String,
    pub redirect_chain: Vec<String>,
    pub duration_ms: u64,
}

#[derive(Debug, Clone)]
pub struct Tier0Client {
    policy: EgressPolicy,
    max_body_bytes: usize,
}

impl Tier0Client {
    pub fn new(policy: EgressPolicy) -> Self {
        Self {
            policy,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
        }
    }

    pub fn strict() -> Self {
        Self::new(EgressPolicy::default())
    }

    pub fn with_max_body_bytes(mut self, max_body_bytes: usize) -> Self {
        self.max_body_bytes = max_body_bytes;
        self
    }

    pub fn policy(&self) -> &EgressPolicy {
        &self.policy
    }

    pub async fn fetch(&self, request: FetchRequest) -> Result<FetchResponse, VantaError> {
        let jar = Arc::new(Jar::default());
        seed_cookie_jar(&jar, &request.cookies, Some(&request.url));
        self.fetch_with_jar(request, jar, &[]).await
    }

    pub(crate) async fn fetch_with_jar(
        &self,
        request: FetchRequest,
        jar: Arc<Jar>,
        auth_headers: &[FlowHeader],
    ) -> Result<FetchResponse, VantaError> {
        let started = Instant::now();
        let timeout_ms = if request.timeout_ms == 0 {
            DEFAULT_TIMEOUT_MS
        } else {
            request.timeout_ms
        };
        let deadline = started + Duration::from_millis(timeout_ms);

        let mut current_method = parse_method(&request.method)?;
        let mut current_url = parse_http_url(&request.url)?;
        let mut current_headers = request.headers;
        let mut current_body = request.body;
        let mut redirect_chain = Vec::new();
        let mut redirects_followed = 0usize;

        loop {
            let resolved = self.validate_and_resolve(&current_url, deadline).await?;

            let remaining = remaining_duration(deadline)?;
            let client = build_pinned_client(&resolved, Arc::clone(&jar), remaining)?;
            let header_map = build_header_map(&current_headers, current_method == Method::GET)?;

            let mut req_builder = client
                .request(current_method.clone(), current_url.as_str())
                .headers(header_map);

            if let Some(body) = &current_body {
                req_builder = req_builder.body(body.clone());
            }

            let send_remaining = remaining_duration(deadline)?;
            let response = tokio::time::timeout(send_remaining, req_builder.send())
                .await
                .map_err(|_| VantaError::new(ErrorCode::Timeout, "HTTP request timed out"))?
                .map_err(map_reqwest_error)?;

            let status = response.status();
            let resp_headers = extract_response_headers(response.headers());

            if is_redirect_status(status.as_u16())
                && let Some(location) = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
            {
                if redirects_followed >= request.max_redirects {
                    return Err(VantaError::with_detail(
                        ErrorCode::LimitExceeded,
                        format!(
                            "exceeded maximum redirect limit ({})",
                            request.max_redirects
                        ),
                        current_url.to_string(),
                    ));
                }

                let next_url = current_url.join(location).map_err(|err| {
                    VantaError::with_detail(
                        ErrorCode::TransportFailed,
                        "invalid redirect Location header",
                        err.to_string(),
                    )
                })?;
                let next_url = parse_http_url(next_url.as_str())?;

                if !same_origin(&current_url, &next_url) {
                    strip_sensitive_cross_origin_headers(&mut current_headers, auth_headers);
                }

                if status.as_u16() == 303
                    || ((status.as_u16() == 301 || status.as_u16() == 302)
                        && current_method == Method::POST)
                {
                    current_method = Method::GET;
                    current_body = None;
                    strip_body_headers(&mut current_headers);
                }

                redirect_chain.push(current_url.to_string());
                current_url = next_url;
                redirects_followed += 1;
                continue;
            }

            let body = read_body_bounded(response, self.max_body_bytes, deadline).await?;
            let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

            return Ok(FetchResponse {
                final_url: current_url.to_string(),
                status: status.as_u16(),
                headers: resp_headers,
                body,
                redirect_chain,
                duration_ms,
            });
        }
    }

    async fn validate_and_resolve(
        &self,
        url: &Url,
        deadline: Instant,
    ) -> Result<ResolvedTarget, VantaError> {
        let target = self.policy.check_url(url.as_str())?;
        match target {
            EgressTarget::Blank => Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "about:blank is not a valid HTTP fetch target",
            )),
            EgressTarget::Address { ip, port } => Ok(ResolvedTarget {
                pin_host: None,
                pinned_addrs: vec![SocketAddr::new(ip, port)],
            }),
            EgressTarget::Name { host, port } => {
                if url.host_str() != Some(host.as_str()) {
                    return Err(VantaError::with_detail(
                        ErrorCode::SsrfBlocked,
                        "URL host differs from the host the egress policy checked",
                        host,
                    ));
                }

                let remaining = remaining_duration(deadline)?;
                let lookup_fut = tokio::net::lookup_host((host.as_str(), port));
                let addrs = tokio::time::timeout(remaining, lookup_fut)
                    .await
                    .map_err(|_| {
                        VantaError::with_detail(
                            ErrorCode::Timeout,
                            "DNS lookup timed out",
                            host.clone(),
                        )
                    })?
                    .map_err(|err| {
                        VantaError::with_detail(
                            ErrorCode::TransportFailed,
                            format!("DNS lookup failed for '{host}'"),
                            err.to_string(),
                        )
                    })?;

                let raw_ips: Vec<IpAddr> = addrs.map(|sa| sa.ip()).collect();
                let validated_ips = self.policy.check_resolved_ips(&host, &raw_ips)?;
                let pinned_addrs: Vec<SocketAddr> = validated_ips
                    .into_iter()
                    .map(|ip| SocketAddr::new(ip, port))
                    .collect();

                Ok(ResolvedTarget {
                    pin_host: Some(host),
                    pinned_addrs,
                })
            }
        }
    }
}

struct ResolvedTarget {
    pin_host: Option<String>,
    pinned_addrs: Vec<SocketAddr>,
}

struct RefuseUnpinned;

impl Resolve for RefuseUnpinned {
    fn resolve(&self, name: Name) -> Resolving {
        let message = format!("refusing to resolve unpinned host '{}'", name.as_str());
        Box::pin(std::future::ready(Err(message.into())))
    }
}

fn build_pinned_client(
    resolved: &ResolvedTarget,
    jar: Arc<Jar>,
    timeout: Duration,
) -> Result<Client, VantaError> {
    let mut builder = Client::builder()
        .redirect(RedirectPolicy::none())
        .cookie_provider(jar)
        .no_proxy()
        .dns_resolver(Arc::new(RefuseUnpinned))
        .timeout(timeout);

    if let Some(host) = &resolved.pin_host {
        builder = builder.resolve_to_addrs(host, &resolved.pinned_addrs);
    }

    builder.build().map_err(|err| {
        VantaError::with_detail(
            ErrorCode::Internal,
            "failed to build HTTP client",
            err.to_string(),
        )
    })
}

fn parse_method(method: &str) -> Result<Method, VantaError> {
    let trimmed = method.trim();
    if trimmed.is_empty() {
        return Err(VantaError::new(
            ErrorCode::InvalidArgument,
            "HTTP method must not be empty",
        ));
    }
    Method::from_bytes(trimmed.to_ascii_uppercase().as_bytes()).map_err(|err| {
        VantaError::with_detail(
            ErrorCode::InvalidArgument,
            format!("invalid HTTP method '{method}'"),
            err.to_string(),
        )
    })
}

pub(crate) fn parse_http_url(raw: &str) -> Result<Url, VantaError> {
    let mut url = Url::parse(raw).map_err(|err| {
        VantaError::with_detail(
            ErrorCode::InvalidArgument,
            format!("invalid URL '{raw}'"),
            err.to_string(),
        )
    })?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(VantaError::with_detail(
            ErrorCode::InvalidArgument,
            format!(
                "unsupported URL scheme '{}' (expected http or https)",
                url.scheme()
            ),
            raw,
        ));
    }
    if let Some(host) = url.host_str().and_then(|h| h.strip_suffix('.')) {
        let host = host.to_string();
        url.set_host(Some(&host)).map_err(|err| {
            VantaError::with_detail(
                ErrorCode::InvalidArgument,
                format!("invalid URL host '{host}'"),
                err.to_string(),
            )
        })?;
    }
    Ok(url)
}

fn build_header_map(headers: &[FlowHeader], is_get: bool) -> Result<HeaderMap, VantaError> {
    let mut map = HeaderMap::new();

    for (name, value) in DEFAULT_BROWSER_HEADERS {
        if !has_header_ignore_ascii_case(headers, name) {
            let header_name = HeaderName::from_static(name);
            let header_value = HeaderValue::from_static(value);
            map.insert(header_name, header_value);
        }
    }
    if is_get && !has_header_ignore_ascii_case(headers, DEFAULT_SEC_FETCH_USER.0) {
        map.insert(
            HeaderName::from_static(DEFAULT_SEC_FETCH_USER.0),
            HeaderValue::from_static(DEFAULT_SEC_FETCH_USER.1),
        );
    }

    for header in headers {
        let name = HeaderName::from_bytes(header.name.trim().as_bytes()).map_err(|err| {
            VantaError::with_detail(
                ErrorCode::InvalidArgument,
                format!("invalid HTTP header name '{}'", header.name),
                err.to_string(),
            )
        })?;
        let value = HeaderValue::from_str(&header.value).map_err(|err| {
            VantaError::with_detail(
                ErrorCode::InvalidArgument,
                format!("invalid HTTP header value for '{}'", header.name),
                err.to_string(),
            )
        })?;
        map.append(name, value);
    }

    Ok(map)
}

fn has_header_ignore_ascii_case(headers: &[FlowHeader], target: &str) -> bool {
    headers
        .iter()
        .any(|h| h.name.trim().eq_ignore_ascii_case(target))
}

fn extract_response_headers(headers: &HeaderMap) -> Vec<FlowHeader> {
    headers
        .iter()
        .map(|(name, value)| FlowHeader {
            name: name.as_str().to_string(),
            value: String::from_utf8_lossy(value.as_bytes()).into_owned(),
        })
        .collect()
}

fn is_redirect_status(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

pub(crate) fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

fn strip_sensitive_cross_origin_headers(
    headers: &mut Vec<FlowHeader>,
    auth_headers: &[FlowHeader],
) {
    headers.retain(|h| {
        !is_credential_header(&h.name) && !has_header_ignore_ascii_case(auth_headers, h.name.trim())
    });
}

fn strip_body_headers(headers: &mut Vec<FlowHeader>) {
    headers.retain(|h| {
        !h.name.trim().eq_ignore_ascii_case("content-length")
            && !h.name.trim().eq_ignore_ascii_case("content-type")
            && !h.name.trim().eq_ignore_ascii_case("transfer-encoding")
    });
}

fn remaining_duration(deadline: Instant) -> Result<Duration, VantaError> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| VantaError::new(ErrorCode::Timeout, "HTTP request timed out"))
}

async fn read_body_bounded(
    mut response: reqwest::Response,
    max_bytes: usize,
    deadline: Instant,
) -> Result<String, VantaError> {
    let mut buf = Vec::new();
    loop {
        let remaining = remaining_duration(deadline)?;
        let chunk = tokio::time::timeout(remaining, response.chunk())
            .await
            .map_err(|_| VantaError::new(ErrorCode::Timeout, "HTTP response body timed out"))?
            .map_err(map_reqwest_error)?;

        match chunk {
            Some(bytes) => {
                if buf.len().saturating_add(bytes.len()) > max_bytes {
                    return Err(VantaError::new(
                        ErrorCode::LimitExceeded,
                        format!("response body exceeded limit of {max_bytes} bytes"),
                    ));
                }
                buf.extend_from_slice(&bytes);
            }
            None => break,
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn map_reqwest_error(err: reqwest::Error) -> VantaError {
    if err.is_timeout() {
        VantaError::with_detail(
            ErrorCode::Timeout,
            "HTTP request timed out",
            err.to_string(),
        )
    } else {
        VantaError::with_detail(
            ErrorCode::TransportFailed,
            "HTTP request failed",
            err.to_string(),
        )
    }
}

pub(crate) fn seed_cookie_jar(jar: &Jar, cookies: &[CookieEntry], fallback_url: Option<&str>) {
    let fallback_parsed = fallback_url.and_then(|u| parse_http_url(u).ok());

    for cookie in cookies {
        if cookie.name.trim().is_empty() {
            continue;
        }
        let target_url = cookie_registration_url(cookie, fallback_parsed.as_ref());
        let Some(url) = target_url else {
            continue;
        };

        let mut header = format!("{}={}", cookie.name.trim(), cookie.value);
        if !cookie.path.is_empty() {
            header.push_str("; Path=");
            header.push_str(&cookie.path);
        }
        if !cookie.domain.is_empty() {
            header.push_str("; Domain=");
            header.push_str(&cookie.domain);
        }
        if cookie.secure {
            header.push_str("; Secure");
        }
        if cookie.http_only {
            header.push_str("; HttpOnly");
        }
        jar.add_cookie_str(&header, &url);
    }
}

fn cookie_registration_url(cookie: &CookieEntry, fallback: Option<&Url>) -> Option<Url> {
    let domain = cookie.domain.trim().trim_start_matches('.');
    if !domain.is_empty() {
        let scheme = if cookie.secure { "https" } else { "http" };
        let path = if cookie.path.starts_with('/') {
            cookie.path.as_str()
        } else {
            "/"
        };
        let host = if domain.contains(':') && !domain.starts_with('[') {
            format!("[{domain}]")
        } else {
            domain.to_string()
        };
        if let Ok(url) = Url::parse(&format!("{scheme}://{host}{path}")) {
            return Some(url);
        }
    }
    fallback.cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_browser_headers_are_applied_and_overridable() {
        let headers = vec![FlowHeader::new("User-Agent", "CustomAgent/1.0")];
        let map = build_header_map(&headers, true).expect("valid headers");
        assert_eq!(
            map.get("user-agent").and_then(|v| v.to_str().ok()),
            Some("CustomAgent/1.0")
        );
        assert!(map.contains_key("accept"));
        assert!(map.contains_key("accept-language"));
        assert_eq!(
            map.get("sec-fetch-mode").and_then(|v| v.to_str().ok()),
            Some("navigate")
        );
        assert_eq!(
            map.get("sec-fetch-user").and_then(|v| v.to_str().ok()),
            Some("?1")
        );
    }

    #[test]
    fn cross_origin_redirect_strips_sensitive_headers() {
        let mut headers = vec![
            FlowHeader::new("Authorization", "Bearer secret"),
            FlowHeader::new("Cookie", "sid=123"),
            FlowHeader::new("X-Api-Key", "k"),
            FlowHeader::new("X-CSRF-Token", "c"),
            FlowHeader::new("X-Tenant", "caller-auth"),
            FlowHeader::new("X-Custom", "keep"),
        ];
        let auth = [FlowHeader::new("x-tenant", "caller-auth")];
        strip_sensitive_cross_origin_headers(&mut headers, &auth);
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].name, "X-Custom");
    }

    async fn spawn_counting_server() -> (SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            }
        });
        (addr, hits)
    }

    #[tokio::test]
    async fn trailing_dot_host_is_dialed_at_its_pin_and_unpinned_names_are_refused() {
        let (addr, hits) = spawn_counting_server().await;
        let port = addr.port();
        let resolved = ResolvedTarget {
            pin_host: Some("rebind.test".to_string()),
            pinned_addrs: vec![addr],
        };
        let client =
            build_pinned_client(&resolved, Arc::new(Jar::default()), Duration::from_secs(5))
                .expect("client");

        for raw in [
            format!("http://rebind.test:{port}/"),
            format!("http://rebind.test.:{port}/"),
            format!("http://REBIND.test.:{port}/"),
        ] {
            let url = parse_http_url(&raw).expect("valid url");
            assert_eq!(url.host_str(), Some("rebind.test"));
            let response = client.get(url.as_str()).send().await.expect("pinned");
            assert_eq!(response.status().as_u16(), 200);
        }
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 3);

        for raw in [
            format!("http://rebind.test.:{port}/"),
            format!("http://localhost:{port}/"),
        ] {
            let err = client.get(&raw).send().await.expect_err("unpinned name");
            assert!(
                format!("{err:?}").contains("refusing to resolve unpinned host"),
                "{err:?}"
            );
        }
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[test]
    fn rejects_non_http_schemes() {
        let err = parse_http_url("file:///etc/passwd").expect_err("must reject file scheme");
        assert_eq!(err.code, ErrorCode::InvalidArgument);
    }
}
