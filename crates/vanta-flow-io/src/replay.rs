use crate::client::{
    DEFAULT_MAX_REDIRECTS, DEFAULT_TIMEOUT_MS, FetchRequest, FetchResponse, Tier0Client,
    parse_http_url, same_origin, seed_cookie_jar,
};
use reqwest::cookie::Jar;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;
use vanta_flow_core::{FlowHeader, FlowSpec, render_step};
use vanta_policy::EgressPolicy;
use vanta_proto::{CookieEntry, VantaError};

pub const DEFAULT_BODY_PREVIEW_CHARS: usize = 512;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FlowReplayOptions {
    pub cookies: Vec<CookieEntry>,

    pub auth_headers: Vec<FlowHeader>,
    pub max_redirects: usize,
    pub timeout_ms: u64,
    pub body_preview_chars: usize,
}

impl Default for FlowReplayOptions {
    fn default() -> Self {
        Self {
            cookies: Vec::new(),
            auth_headers: Vec::new(),
            max_redirects: DEFAULT_MAX_REDIRECTS,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            body_preview_chars: DEFAULT_BODY_PREVIEW_CHARS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlowStepOutcome {
    pub step_index: usize,
    pub method: String,
    pub url: String,
    pub status: u16,
    pub body_preview: String,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum FlowReplayOutcome {
    Completed {
        steps: Vec<FlowStepOutcome>,
        total_duration_ms: u64,
    },

    EscalationRequired {
        step_index: usize,
        status: u16,
        reason: String,
        completed_steps: Vec<FlowStepOutcome>,
    },
}

impl Tier0Client {
    pub async fn replay_flow(
        &self,
        spec: &FlowSpec,
        params: &BTreeMap<String, String>,
        options: &FlowReplayOptions,
    ) -> Result<FlowReplayOutcome, VantaError> {
        let started = Instant::now();
        let effective_params = merge_param_defaults(spec, params);

        let jar = Arc::new(Jar::default());
        seed_cookie_jar(&jar, &options.cookies, spec.origin.as_deref());

        let flow_origin = spec
            .origin
            .as_deref()
            .and_then(|origin| parse_http_url(origin).ok());

        let preview_limit = if options.body_preview_chars == 0 {
            DEFAULT_BODY_PREVIEW_CHARS
        } else {
            options.body_preview_chars
        };

        let mut completed_steps = Vec::with_capacity(spec.steps.len());

        for (step_index, step) in spec.steps.iter().enumerate() {
            let rendered = render_step(step, &effective_params)?;

            let mut headers = rendered.headers;
            let step_url = parse_http_url(&rendered.url)?;
            let auth_headers = match &flow_origin {
                Some(origin) if same_origin(origin, &step_url) => options.auth_headers.as_slice(),
                _ => &[],
            };
            for auth_header in auth_headers {
                let already_present = headers
                    .iter()
                    .any(|h| h.name.trim().eq_ignore_ascii_case(auth_header.name.trim()));
                if !already_present {
                    headers.push(auth_header.clone());
                }
            }

            let fetch_req = FetchRequest {
                url: rendered.url.clone(),
                method: rendered.method.clone(),
                headers,
                body: rendered.body,
                max_redirects: options.max_redirects,
                timeout_ms: options.timeout_ms,
                cookies: Vec::new(),
            };

            let response = self
                .fetch_with_jar(fetch_req, Arc::clone(&jar), auth_headers)
                .await?;

            if let Some(reason) = detect_escalation(&response) {
                return Ok(FlowReplayOutcome::EscalationRequired {
                    step_index,
                    status: response.status,
                    reason,
                    completed_steps,
                });
            }

            completed_steps.push(FlowStepOutcome {
                step_index,
                method: rendered.method,
                url: response.final_url,
                status: response.status,
                body_preview: truncate_preview(&response.body, preview_limit),
                duration_ms: response.duration_ms,
            });
        }

        let total_duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(FlowReplayOutcome::Completed {
            steps: completed_steps,
            total_duration_ms,
        })
    }
}

pub async fn replay_flow(
    spec: &FlowSpec,
    params: &BTreeMap<String, String>,
    options: &FlowReplayOptions,
    policy: &EgressPolicy,
) -> Result<FlowReplayOutcome, VantaError> {
    let client = Tier0Client::new(policy.clone());
    client.replay_flow(spec, params, options).await
}

pub fn detect_escalation(response: &FetchResponse) -> Option<String> {
    let has_cf_mitigated = response.headers.iter().any(|h| {
        h.name.eq_ignore_ascii_case("cf-mitigated")
            && h.value.to_ascii_lowercase().contains("challenge")
    });

    if response.status == 401 {
        return Some("HTTP 401 Unauthorized: authentication required".to_string());
    }

    if response.status == 403 {
        if has_cf_mitigated || contains_bot_challenge_marker(&response.body) {
            return Some("HTTP 403 Forbidden: Cloudflare/bot challenge detected".to_string());
        }
        return Some("HTTP 403 Forbidden: access denied or session expired".to_string());
    }

    if has_cf_mitigated {
        return Some(format!(
            "HTTP {}: Cloudflare challenge header (cf-mitigated) detected",
            response.status
        ));
    }

    if matches!(response.status, 429 | 503) && contains_bot_challenge_marker(&response.body) {
        return Some(format!(
            "HTTP {}: bot/WAF challenge page detected",
            response.status
        ));
    }

    None
}

fn contains_bot_challenge_marker(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    const MARKERS: [&str; 6] = [
        "just a moment...",
        "cf-browser-verification",
        "challenge-platform",
        "__cf_chl_",
        "attention required! | cloudflare",
        "checking your browser before accessing",
    ];
    MARKERS.iter().any(|marker| lower.contains(marker))
}

fn merge_param_defaults(
    spec: &FlowSpec,
    provided: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut merged = BTreeMap::new();
    for param in &spec.params {
        if let Some(default_val) = &param.default_value {
            merged.insert(param.name.clone(), default_val.clone());
        }
    }
    for (k, v) in provided {
        merged.insert(k.clone(), v.clone());
    }
    merged
}

fn truncate_preview(body: &str, max_chars: usize) -> String {
    let mut iter = body.chars();
    let preview: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{preview}...")
    } else {
        preview
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_response(status: u16, headers: Vec<FlowHeader>, body: &str) -> FetchResponse {
        FetchResponse {
            final_url: "https://example.com".to_string(),
            status,
            headers,
            body: body.to_string(),
            redirect_chain: Vec::new(),
            duration_ms: 5,
        }
    }

    #[test]
    fn detects_401_403_and_cloudflare_challenges() {
        let r401 = sample_response(401, vec![], "unauthorized");
        assert!(detect_escalation(&r401).is_some());

        let r403 = sample_response(403, vec![], "forbidden");
        assert!(detect_escalation(&r403).is_some());

        let cf_503 = sample_response(
            503,
            vec![FlowHeader::new("server", "cloudflare")],
            "<html><title>Just a moment...</title></html>",
        );
        assert!(detect_escalation(&cf_503).is_some());

        let cf_header = sample_response(
            429,
            vec![FlowHeader::new("cf-mitigated", "challenge")],
            "rate limited",
        );
        assert!(detect_escalation(&cf_header).is_some());

        let ok = sample_response(200, vec![], "<html>ok</html>");
        assert!(detect_escalation(&ok).is_none());
    }

    #[test]
    fn truncate_preview_handles_multibyte_utf8_safely() {
        let s = "héllo 🌍 world";
        assert_eq!(truncate_preview(s, 7), "héllo 🌍...");
        assert_eq!(truncate_preview(s, 50), s);
    }
}
