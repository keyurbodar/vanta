use crate::ControlPlane;
use crate::error::{ApiError, invalid};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, header};
use axum::middleware::Next;
use axum::response::Response;
use std::net::IpAddr;
use std::sync::Arc;
use vanta_proto::{ErrorCode, VantaError};
use vanta_viewer::is_embed_origin_allowed;

pub(crate) async fn require_api_access(
    State(ctl): State<Arc<ControlPlane>>,
    request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    check_api_access(&ctl, request.headers())?;
    Ok(next.run(request).await)
}

fn check_api_access(ctl: &ControlPlane, headers: &HeaderMap) -> Result<(), ApiError> {
    if headers.contains_key(header::ORIGIN) {
        let origin = header_text(headers, header::ORIGIN).unwrap_or_default();
        let listed = ctl.config.allow_origins.iter().any(|o| o == origin);
        if !listed && !is_same_origin(origin, headers) {
            return Err(ApiError::forbidden("origin is not allowed to call the API"));
        }
    }
    let Some(expected) = &ctl.config.api_token else {
        let host = header_text(headers, header::HOST);
        if headers.contains_key(header::HOST) && !host.is_some_and(is_loopback_authority) {
            return Err(ApiError::forbidden(
                "without an API token, only loopback hosts are served",
            ));
        }
        return Ok(());
    };
    match bearer_token(headers) {
        Some(token) if constant_time_eq(token.as_bytes(), expected.as_bytes()) => Ok(()),
        _ => Err(VantaError::new(ErrorCode::AuthFailed, "missing or wrong API token").into()),
    }
}

pub(crate) fn check_embedder(
    allow_origins: &[String],
    headers: &HeaderMap,
) -> Result<(), ApiError> {
    for name in [header::ORIGIN, header::REFERER] {
        if !headers.contains_key(&name) {
            continue;
        }
        let origin = header_text(headers, name)
            .map(origin_of)
            .unwrap_or_default();
        if !is_same_origin(origin, headers) && !is_embed_origin_allowed(origin, allow_origins) {
            return Err(ApiError::forbidden(
                "this origin may not embed the live view",
            ));
        }
    }
    Ok(())
}

pub(crate) fn frame_ancestors(allow_origins: &[String]) -> String {
    if allow_origins.is_empty() {
        return "frame-ancestors 'self' https: http://localhost:* http://127.0.0.1:*".to_owned();
    }
    format!("frame-ancestors 'self' {}", allow_origins.join(" "))
}

pub(crate) fn validate_allow_origins(origins: &[String]) -> Result<(), VantaError> {
    for origin in origins {
        let authority = origin
            .strip_prefix("https://")
            .or_else(|| origin.strip_prefix("http://"));

        let well_formed = authority
            .is_some_and(|authority| is_embed_origin_allowed(&format!("https://{authority}"), &[]));
        if !well_formed {
            return Err(invalid(format!(
                "allowed origin '{origin}' is not of the form https://host[:port]"
            )));
        }
    }
    Ok(())
}

pub(crate) fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let (scheme, token) = header_text(headers, header::AUTHORIZATION)?.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then_some(token.trim())
}

fn header_text(headers: &HeaderMap, name: HeaderName) -> Option<&str> {
    headers.get(name)?.to_str().ok()
}

pub(crate) fn origin_of(url: &str) -> &str {
    let Some(start) = url.find("://").map(|at| at + 3) else {
        return url;
    };
    let end = url[start..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |at| start + at);
    &url[..end]
}

fn is_same_origin(origin: &str, headers: &HeaderMap) -> bool {
    let authority = origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"));
    match (authority, header_text(headers, header::HOST)) {
        (Some(authority), Some(host)) => authority.eq_ignore_ascii_case(host),
        _ => false,
    }
}

fn is_loopback_authority(authority: &str) -> bool {
    let host = match authority.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or_default(),
        None => authority.split(':').next().unwrap_or_default(),
    };
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let difference = a.iter().zip(b).fold(0, |acc, (x, y)| acc | (x ^ y));
    a.len() == b.len() && std::hint::black_box(difference) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins_are_cut_out_of_referers() {
        assert_eq!(origin_of("https://a.com/x?y#z"), "https://a.com");
        assert_eq!(origin_of("https://a.com?y"), "https://a.com");
        assert_eq!(origin_of("https://a.com"), "https://a.com");
        assert_eq!(origin_of("about:blank"), "about:blank");
    }

    #[test]
    fn loopback_hosts_are_recognized() {
        for host in ["localhost", "LOCALHOST:1", "127.0.0.1:8443", "[::1]:8443"] {
            assert!(is_loopback_authority(host), "{host}");
        }
        for host in ["evil.com", "localhost.evil.com", "10.0.0.1:1", "[::2]", ""] {
            assert!(!is_loopback_authority(host), "{host}");
        }
    }

    #[test]
    fn allowed_origins_cannot_inject_header_directives() {
        let check = |origin: &str| validate_allow_origins(&[origin.to_owned()]);
        assert!(check("https://app.example.com").is_ok());
        assert!(check("http://intranet:8080").is_ok());
        for bad in [
            "*",
            "https://a.com; script-src *",
            "https://a.com/x",
            "null",
            "",
        ] {
            assert!(check(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn token_comparison_is_exact() {
        assert!(constant_time_eq(b"abc", b"abc"));
        for other in [&b"abd"[..], b"ab", b"abcd", b""] {
            assert!(!constant_time_eq(other, b"abc"));
        }
    }
}
