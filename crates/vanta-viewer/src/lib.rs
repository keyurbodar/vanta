#![forbid(unsafe_code)]

use std::net::{Ipv4Addr, Ipv6Addr};
use vanta_proto::{EngineKind, RenderMode, engine_caps};

pub const WEBRTC_VIEWER_HTML: &str = include_str!("../../../viewer/webrtc/index.html");

pub const BARE_CANVAS_VIEWER_HTML: &str = include_str!("../../../viewer/bare-canvas/index.html");

const READ_ONLY_LOCK_SCRIPT: &str = "<script>window.VANTA_LIVE_VIEW_READ_ONLY=true;window.KERNEL_LIVE_VIEW_READ_ONLY=true;</script>";

const WEBRTC_SCRIPT_OFFSET: usize = script_offset(WEBRTC_VIEWER_HTML);
const BARE_CANVAS_SCRIPT_OFFSET: usize = script_offset(BARE_CANVAS_VIEWER_HTML);

const fn script_offset(html: &str) -> usize {
    const TAG: &[u8] = b"<script>";
    let html = html.as_bytes();
    let mut start = 0;
    while start + TAG.len() <= html.len() {
        let mut matched = 0;
        while matched < TAG.len() && html[start + matched] == TAG[matched] {
            matched += 1;
        }
        if matched == TAG.len() {
            return start;
        }
        start += 1;
    }
    panic!("viewer HTML has no <script> tag")
}

pub fn render_viewer_html(mode: RenderMode, engine: EngineKind, read_only_locked: bool) -> String {
    let webrtc = mode == RenderMode::Headful && engine_caps(engine).has_webrtc_headful;
    let (html, offset) = if webrtc {
        (WEBRTC_VIEWER_HTML, WEBRTC_SCRIPT_OFFSET)
    } else {
        (BARE_CANVAS_VIEWER_HTML, BARE_CANVAS_SCRIPT_OFFSET)
    };
    if !read_only_locked {
        return html.to_owned();
    }
    let (before, from_script) = html.split_at(offset);
    [before, READ_ONLY_LOCK_SCRIPT, from_script].concat()
}

pub fn parse_read_only_query(query: &str) -> bool {
    let query = query.strip_prefix('?').unwrap_or(query);
    ["readOnly", "readonly", "ro"]
        .into_iter()
        .find_map(|alias| {
            query.split('&').find_map(|pair| {
                let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                (percent_decode(key) == alias.as_bytes()).then_some(value)
            })
        })
        .is_some_and(|value| {
            let value = percent_decode(value);
            [&b"1"[..], b"true", b"yes"]
                .iter()
                .any(|truthy| value.eq_ignore_ascii_case(truthy))
        })
}

fn percent_decode(input: &str) -> Vec<u8> {
    let hex = |byte: Option<&u8>| byte.and_then(|b| char::from(*b).to_digit(16));
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let (Some(high), Some(low)) = (hex(bytes.get(i + 1)), hex(bytes.get(i + 2)))
        {
            out.push((high * 16 + low) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

pub fn is_embed_origin_allowed(origin: &str, allowlist: &[String]) -> bool {
    if origin.is_empty() || origin.eq_ignore_ascii_case("null") {
        return false;
    }
    if !allowlist.is_empty() {
        return allowlist.iter().any(|allowed| allowed == origin);
    }
    if let Some(authority) = origin.strip_prefix("https://") {
        parse_host(authority).is_some()
    } else if let Some(authority) = origin.strip_prefix("http://") {
        parse_host(authority).is_some_and(is_loopback_host)
    } else {
        false
    }
}

fn parse_host(authority: &str) -> Option<&str> {
    let host_end = if authority.starts_with('[') {
        authority.find(']')? + 1
    } else {
        authority.find(':').unwrap_or(authority.len())
    };
    let (host, port) = authority.split_at(host_end);

    let host_ok = match ipv6_literal(host) {
        Some(address) => address.parse::<Ipv6Addr>().is_ok(),
        None => {
            !host.is_empty()
                && host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        }
    };
    let port_ok = port.is_empty()
        || port.strip_prefix(':').is_some_and(|digits| {
            digits.bytes().all(|b| b.is_ascii_digit()) && digits.parse::<u16>().is_ok()
        });
    (host_ok && port_ok).then_some(host)
}

fn ipv6_literal(host: &str) -> Option<&str> {
    host.strip_prefix('[')?.strip_suffix(']')
}

fn is_loopback_host(host: &str) -> bool {
    if let Some(address) = ipv6_literal(host) {
        return address.parse::<Ipv6Addr>().is_ok_and(|ip| ip.is_loopback());
    }
    host == "localhost" || host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENGINES: [EngineKind; 5] = [
        EngineKind::Chrome,
        EngineKind::BloodBrowser,
        EngineKind::Firefox,
        EngineKind::Lightpanda,
        EngineKind::Obscura,
    ];

    #[test]
    fn embedded_viewers_are_the_expected_pages() {
        assert!(WEBRTC_VIEWER_HTML.contains("<video id=\"video\""));
        assert!(WEBRTC_VIEWER_HTML.contains("RTCPeerConnection"));
        assert!(BARE_CANVAS_VIEWER_HTML.contains("<canvas id=\"viewport\""));
    }

    #[test]
    fn selects_viewer_by_mode_and_engine() {
        for engine in ENGINES {
            assert_eq!(
                render_viewer_html(RenderMode::Headless, engine, false),
                BARE_CANVAS_VIEWER_HTML
            );
            let expected = match engine {
                EngineKind::Chrome | EngineKind::Firefox => WEBRTC_VIEWER_HTML,
                _ => BARE_CANVAS_VIEWER_HTML,
            };
            assert_eq!(
                render_viewer_html(RenderMode::Headful, engine, false),
                expected
            );
        }
    }

    #[test]
    fn read_only_lock_precedes_viewer_script_in_both_viewers() {
        for (mode, original) in [
            (RenderMode::Headful, WEBRTC_VIEWER_HTML),
            (RenderMode::Headless, BARE_CANVAS_VIEWER_HTML),
        ] {
            assert!(!original.contains(READ_ONLY_LOCK_SCRIPT));
            let html = render_viewer_html(mode, EngineKind::Chrome, true);
            let lock = html.find(READ_ONLY_LOCK_SCRIPT).expect("lock injected");
            let check = html
                .find("window.VANTA_LIVE_VIEW_READ_ONLY ||")
                .expect("viewer reads the lock");
            assert!(lock < check);
            assert_eq!(html.replacen(READ_ONLY_LOCK_SCRIPT, "", 1), original);
        }
    }

    #[test]
    fn webrtc_viewer_has_canvas_fallback_and_preserves_read_only_lock() {
        let html = render_viewer_html(RenderMode::Headful, EngineKind::Chrome, true);

        assert!(html.contains("<video id=\"video\""));
        assert!(html.contains("<canvas id=\"viewport\""));
        assert!(!html.contains("<header") && !html.contains("<nav") && !html.contains("<button"));

        assert!(html.contains("WEBRTC_FALLBACK_TIMEOUT_MS = 2500"));
        assert!(html.contains("VideoDecoder"));
        assert!(html.contains("oniceconnectionstatechange"));
        assert!(html.contains("'failed'") && html.contains("'disconnected'"));
        assert!(html.contains("fallbackToCanvas"));

        assert!(html.contains("'/stream'") && html.contains("'/ws'"));
        assert!(html.contains("q.set('t', token)"));
        assert!(html.contains("q.set('ro', '1')"));

        let lock = html.find(READ_ONLY_LOCK_SCRIPT).expect("lock injected");
        let check = html
            .find("window.VANTA_LIVE_VIEW_READ_ONLY ||")
            .expect("viewer reads the lock");
        assert!(lock < check);
        assert!(html.contains("canvas.classList.toggle('readonly', readOnly)"));
        assert!(html.contains(
            "if (readOnly || !fallbackWs || fallbackWs.readyState !== WebSocket.OPEN) return;"
        ));
    }

    #[test]
    fn read_only_query_accepts_every_alias_and_truthy_value() {
        for key in ["readOnly", "readonly", "ro"] {
            for value in ["1", "true", "yes", "TRUE", "Yes"] {
                assert!(parse_read_only_query(&format!("{key}={value}")));
                assert!(parse_read_only_query(&format!("?t=abc&{key}={value}&x=1")));
            }
            for value in ["0", "false", "no", "", "11", "on"] {
                assert!(!parse_read_only_query(&format!("{key}={value}")));
            }
            assert!(!parse_read_only_query(key));
        }
        for query in ["", "?", "t=ro", "xro=1", "READONLY=1", "r=o=1"] {
            assert!(!parse_read_only_query(query), "{query}");
        }
    }

    #[test]
    fn read_only_query_matches_viewer_precedence_and_decoding() {
        assert!(!parse_read_only_query("ro=1&readOnly=false"));
        assert!(parse_read_only_query("ro=0&readOnly=1"));
        assert!(parse_read_only_query("ro=1&ro=0"));
        assert!(parse_read_only_query("read%4Fnly=%74rue"));
        assert!(!parse_read_only_query("ro=%"));
        assert!(!parse_read_only_query("ro=%zz1"));
        assert!(!parse_read_only_query("ro=é"));
    }

    #[test]
    fn default_origin_policy_allows_https_and_loopback_only() {
        for origin in [
            "https://app.example.com",
            "https://app.example.com:8443",
            "https://[2001:db8::1]",
            "http://localhost:3000",
            "http://127.0.0.1:8080",
            "http://[::1]:8080",
        ] {
            assert!(is_embed_origin_allowed(origin, &[]), "{origin}");
        }
        for origin in [
            "",
            "null",
            "http://evil.com",
            "http://localhost.evil.com",
            "http://127.0.0.1.evil.com",
            "http://localhost@evil.com",
            "http://localhost:80@evil.com",
            "http://[::1].evil.com",
            "http://[2001:db8::1]",
            "https://",
            "https://:443",
            "https://a.com/path",
            "https://a.com:",
            "https://a.com:+80",
            "https://a.com:99999",
            "https://user@a.com",
            "https://a.com https://b.com",
            "javascript:alert(1)",
            "data:text/html,x",
            "file://",
        ] {
            assert!(!is_embed_origin_allowed(origin, &[]), "{origin}");
        }
    }

    #[test]
    fn allowlist_is_exact_and_exhaustive() {
        let allowlist = [
            "https://app.example.com".to_owned(),
            "http://intranet.local:8080".to_owned(),
            "null".to_owned(),
            String::new(),
        ];
        assert!(is_embed_origin_allowed(
            "https://app.example.com",
            &allowlist
        ));
        assert!(is_embed_origin_allowed(
            "http://intranet.local:8080",
            &allowlist
        ));
        for origin in [
            "",
            "null",
            "https://evil.com",
            "https://app.example.com.evil.com",
            "https://app.example.com:8443",
            "http://app.example.com",
            "http://localhost:3000",
        ] {
            assert!(!is_embed_origin_allowed(origin, &allowlist), "{origin}");
        }
    }
}
