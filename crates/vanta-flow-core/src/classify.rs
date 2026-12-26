use serde::{Deserialize, Serialize};
use url::Url;
use vanta_proto::{ErrorCode, VantaError};

pub const PUBLISHABLE_HEADER_ALLOWLIST: &[&str] = &["x-algolia-api-key"];

const TELEMETRY_PATH_SEGMENTS: &[&str] = &[
    "collect",
    "track",
    "beacon",
    "analytics",
    "pixel",
    "telemetry",
    "metrics",
    "rum",
    "sentry",
];

const TELEMETRY_HOST_SUFFIXES: &[&str] = &[
    "google-analytics.com",
    "analytics.google.com",
    "stats.g.doubleclick.net",
    "sentry.io",
    "segment.io",
    "mixpanel.com",
    "amplitude.com",
    "posthog.com",
    "browser-intake-datadoghq.com",
    "plausible.io",
    "hotjar.com",
    "fullstory.com",
    "clarity.ms",
    "nr-data.net",
];

const CREDENTIAL_EXACT_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
    "www-authenticate",
    "proxy-authenticate",
];

const CREDENTIAL_HEADER_WORDS: &[&str] = &["otp", "pin", "mfa"];

const CREDENTIAL_HEADER_SUBSTRINGS: &[&str] = &[
    "token",
    "csrf",
    "xsrf",
    "auth",
    "session",
    "key",
    "secret",
    "password",
    "passwd",
    "credential",
    "code-verifier",
    "code_verifier",
    "passcode",
    "mfa-code",
    "mfa_code",
    "verification-code",
    "verification_code",
];

const BROWSER_SET_EXACT_HEADERS: &[&str] = &[
    "user-agent",
    "dnt",
    "sec-gpc",
    "upgrade-insecure-requests",
    "origin",
    "referer",
];

const DROPPED_EXACT_HEADERS: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-connection",
    "transfer-encoding",
    "te",
    "trailer",
    "upgrade",
    "host",
    "content-length",
    "accept-encoding",
    "cache-control",
    "pragma",
    "if-modified-since",
    "if-none-match",
    "if-match",
    "if-unmodified-since",
    "if-range",
    "range",
    "priority",
    "purpose",
    "x-purpose",
    "traceparent",
    "tracestate",
    "baggage",
    "x-b3-traceid",
    "x-b3-spanid",
    "x-b3-sampled",
    "x-request-id",
    "x-correlation-id",
    "sentry-trace",
    "x-datadog-trace-id",
    "x-datadog-parent-id",
    "x-datadog-sampling-priority",
    "x-datadog-origin",
];

const SECRET_QUERY_EXACT: &[&str] = &[
    "auth",
    "authorization",
    "cookie",
    "pwd",
    "sid",
    "jwt",
    "sig",
    "bearer",
    "key",
    "code",
    "pass",
];

const SECRET_QUERY_WORDS: &[&str] = &["otp", "pin", "mfa"];

const SECRET_QUERY_SUBSTRINGS: &[&str] = &[
    "signature",
    "token",
    "csrf",
    "xsrf",
    "api-key",
    "apikey",
    "api_key",
    "secret",
    "password",
    "passwd",
    "credential",
    "private-key",
    "private_key",
    "access-key",
    "access_key",
    "session-id",
    "session_id",
    "sessionid",
    "auth-key",
    "auth_key",
    "code-verifier",
    "code_verifier",
    "codeverifier",
    "passcode",
    "mfa-code",
    "mfa_code",
    "mfacode",
    "verification-code",
    "verification_code",
    "verificationcode",
];

const SECRET_BODY_WORDS: &[&str] = &[
    "pass", "pwd", "auth", "jwt", "sid", "cookie", "bearer", "otp", "pin", "mfa",
];

const SECRET_BODY_SUBSTRINGS: &[&str] = &[
    "password",
    "passwd",
    "passphrase",
    "passcode",
    "token",
    "secret",
    "apikey",
    "accesskey",
    "privatekey",
    "authkey",
    "authorization",
    "credential",
    "csrf",
    "xsrf",
    "sessionid",
    "codeverifier",
    "mfacode",
    "verificationcode",
];

const PUBLIC_BODY_KEYS: &[&str] = &["maxtokens", "maxcompletiontokens", "maxoutputtokens"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeaderClass {
    Credential,

    Dropped,

    BrowserSet,

    Kept,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactedUrl {
    pub url: String,
    pub redacted_count: usize,
}

pub fn is_telemetry_url(raw_url: &str) -> bool {
    if let Ok(parsed) = Url::parse(raw_url) {
        if let Some(host) = parsed.host_str() {
            let host_lower = host.to_ascii_lowercase();
            if TELEMETRY_HOST_SUFFIXES
                .iter()
                .any(|suffix| host_matches_suffix(&host_lower, suffix))
            {
                return true;
            }
        }
        return path_has_telemetry_segment(parsed.path());
    }

    let path_only = raw_url.split(['?', '#']).next().unwrap_or(raw_url);
    path_has_telemetry_segment(path_only)
}

fn host_matches_suffix(host_lower: &str, suffix: &str) -> bool {
    if host_lower == suffix {
        return true;
    }
    host_lower
        .strip_suffix(suffix)
        .is_some_and(|prefix| prefix.ends_with('.'))
}

fn path_has_telemetry_segment(path: &str) -> bool {
    path.split('/').filter(|seg| !seg.is_empty()).any(|seg| {
        let lower = seg.to_ascii_lowercase();
        let stem = lower.split('.').next().unwrap_or(lower.as_str());
        TELEMETRY_PATH_SEGMENTS.contains(&lower.as_str()) || TELEMETRY_PATH_SEGMENTS.contains(&stem)
    })
}

pub fn classify_header(name: &str) -> HeaderClass {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() || lower.starts_with(':') {
        return HeaderClass::Dropped;
    }

    if PUBLISHABLE_HEADER_ALLOWLIST.contains(&lower.as_str()) {
        return HeaderClass::Kept;
    }

    if CREDENTIAL_EXACT_HEADERS.contains(&lower.as_str())
        || lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| CREDENTIAL_HEADER_WORDS.contains(&word))
        || CREDENTIAL_HEADER_SUBSTRINGS
            .iter()
            .any(|needle| lower.contains(needle))
    {
        return HeaderClass::Credential;
    }

    if BROWSER_SET_EXACT_HEADERS.contains(&lower.as_str())
        || lower.starts_with("sec-ch-")
        || lower.starts_with("sec-fetch-")
    {
        return HeaderClass::BrowserSet;
    }

    if DROPPED_EXACT_HEADERS.contains(&lower.as_str()) {
        return HeaderClass::Dropped;
    }

    HeaderClass::Kept
}

pub fn is_credential_header(name: &str) -> bool {
    classify_header(name) == HeaderClass::Credential
}

pub fn is_secret_query_param(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    SECRET_QUERY_EXACT.contains(&lower.as_str())
        || lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| SECRET_QUERY_WORDS.contains(&word))
        || SECRET_QUERY_SUBSTRINGS
            .iter()
            .any(|needle| lower.contains(needle))
}

pub fn is_secret_body_key(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let is_separator = |c: char| !c.is_ascii_alphanumeric();
    let squashed = lower.replace(is_separator, "");
    if PUBLIC_BODY_KEYS.contains(&squashed.as_str()) {
        return false;
    }
    lower
        .split(is_separator)
        .any(|word| SECRET_BODY_WORDS.contains(&word))
        || SECRET_BODY_SUBSTRINGS
            .iter()
            .any(|needle| squashed.contains(needle))
}

pub fn redact_url_credentials(raw_url: &str) -> Result<RedactedUrl, VantaError> {
    let mut parsed = Url::parse(raw_url).map_err(|err| {
        VantaError::with_detail(
            ErrorCode::InvalidArgument,
            format!("invalid URL '{raw_url}'"),
            err.to_string(),
        )
    })?;

    let mut redacted_count = 0usize;

    if !parsed.username().is_empty() || parsed.password().is_some() {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        redacted_count += 1;
    }

    if let Some(fragment) = parsed.fragment() {
        let fragment_has_secret = fragment.split('&').any(|pair| {
            let key = pair.split('=').next().unwrap_or(pair);
            is_secret_query_param(key)
        });
        if fragment_has_secret {
            redacted_count += 1;
        }
        parsed.set_fragment(None);
    }

    if parsed.query().is_some() {
        let mut kept_pairs: Vec<(String, String)> = Vec::new();
        for (key, value) in parsed.query_pairs() {
            if is_secret_query_param(&key) {
                redacted_count += 1;
            } else {
                kept_pairs.push((key.into_owned(), value.into_owned()));
            }
        }

        if kept_pairs.is_empty() {
            parsed.set_query(None);
        } else {
            let mut serializer = parsed.query_pairs_mut();
            serializer.clear();
            for (k, v) in kept_pairs {
                serializer.append_pair(&k, &v);
            }
        }
    }

    Ok(RedactedUrl {
        url: parsed.to_string(),
        redacted_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn telemetry_urls_are_stripped() {
        let telemetry = [
            "https://example.com/collect?v=2",
            "https://example.com/api/v1/track",
            "https://example.com/beacon.gif",
            "https://example.com/analytics/event",
            "https://example.com/pixel.png?id=1",
            "https://example.com/v2/telemetry",
            "https://example.com/metrics",
            "https://example.com/rum/ingest",
            "https://example.com/sentry/envelope/",
            "https://www.google-analytics.com/g/collect",
            "https://o123.ingest.sentry.io/api/456/envelope/",
        ];
        for url in telemetry {
            assert!(is_telemetry_url(url), "expected telemetry: {url}");
        }

        let normal = [
            "https://example.com/api/v1/search?q=rust",
            "https://example.com/orders/tracking-number/123",
            "https://example.com/products/pixel-phone",
            "https://example.com/graphql",
        ];
        for url in normal {
            assert!(!is_telemetry_url(url), "false positive telemetry: {url}");
        }
    }

    #[test]
    fn header_classification_enforces_redaction_and_allowlist() {
        assert_eq!(classify_header("Authorization"), HeaderClass::Credential);
        assert_eq!(
            classify_header("Proxy-Authorization"),
            HeaderClass::Credential
        );
        assert_eq!(classify_header("Cookie"), HeaderClass::Credential);
        assert_eq!(classify_header("Set-Cookie"), HeaderClass::Credential);
        assert_eq!(classify_header("X-CSRF-Token"), HeaderClass::Credential);
        assert_eq!(classify_header("x-xsrf"), HeaderClass::Credential);
        assert_eq!(classify_header("X-Api-Key"), HeaderClass::Credential);
        assert_eq!(classify_header("X-My-ApiKey"), HeaderClass::Credential);
        assert_eq!(classify_header("X-Client-Secret"), HeaderClass::Credential);

        assert_eq!(classify_header("x-algolia-api-key"), HeaderClass::Kept);
        assert_eq!(classify_header("X-Algolia-API-Key"), HeaderClass::Kept);

        assert_eq!(classify_header("User-Agent"), HeaderClass::BrowserSet);
        assert_eq!(classify_header("Sec-CH-UA"), HeaderClass::BrowserSet);
        assert_eq!(classify_header("Sec-Fetch-Mode"), HeaderClass::BrowserSet);

        assert_eq!(classify_header(":authority"), HeaderClass::Dropped);
        assert_eq!(classify_header("Host"), HeaderClass::Dropped);
        assert_eq!(classify_header("Content-Length"), HeaderClass::Dropped);
        assert_eq!(classify_header("Traceparent"), HeaderClass::Dropped);

        assert_eq!(classify_header("Content-Type"), HeaderClass::Kept);
        assert_eq!(classify_header("Accept"), HeaderClass::Kept);
        assert_eq!(classify_header("X-Requested-With"), HeaderClass::Kept);
    }

    #[test]
    fn url_credential_redaction_strips_userinfo_secret_params_and_fragment() {
        let input = "https://alice:hunter2@api.example.com/v1/items?q=rust&api_key=sk_live_1&token=tok_2&csrf=abc&page=2#access_token=secret";
        let redacted = redact_url_credentials(input).expect("valid url");
        assert_eq!(
            redacted.url,
            "https://api.example.com/v1/items?q=rust&page=2"
        );
        assert_eq!(redacted.redacted_count, 5);
    }
}
