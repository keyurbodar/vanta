use crate::body::{BodyTemplater, render_body};
use crate::classify::{HeaderClass, classify_header, is_telemetry_url, redact_url_credentials};
use crate::model::{
    FLOW_SPEC_VERSION, FlowHeader, FlowParam, FlowSpec, FlowStep, HarCaptureEntry, RenderedStep,
    TypedInput,
};
use std::collections::{BTreeMap, BTreeSet};
use url::Url;
use vanta_proto::{ErrorCode, VantaError};

pub const MIN_TEMPLATE_INPUT_CHARS: usize = 3;

#[derive(Debug, Clone)]
pub(crate) struct Replacement {
    pub(crate) param_name: String,
    pub(crate) value: String,
    char_len: usize,
}

pub fn percent_encode_component(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &byte in input.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0F) as usize] as char);
        }
    }
    out
}

pub fn build_flow_from_capture(
    name: impl Into<String>,
    entries: &[HarCaptureEntry],
    typed_inputs: &[TypedInput],
) -> Result<FlowSpec, VantaError> {
    let replacements = build_replacements(typed_inputs);
    let mut used_params = BTreeSet::new();
    let mut steps = Vec::new();
    let mut origin: Option<String> = None;
    let mut stripped_telemetry_count = 0usize;
    let mut redacted_credential_count = 0usize;

    for entry in entries {
        if is_telemetry_url(&entry.url) {
            stripped_telemetry_count += 1;
            continue;
        }

        let redacted = redact_url_credentials(&entry.url)?;
        redacted_credential_count += redacted.redacted_count;

        if origin.is_none()
            && let Ok(parsed) = Url::parse(&redacted.url)
        {
            origin = Some(extract_origin(&parsed));
        }

        let url_template = template_url(&redacted.url, &replacements, &mut used_params)?;

        let mut kept_headers = Vec::new();
        let mut content_type: Option<String> = None;
        for header in &entry.headers {
            match classify_header(&header.name) {
                HeaderClass::Credential => {
                    redacted_credential_count += 1;
                }
                HeaderClass::Dropped | HeaderClass::BrowserSet => {}
                HeaderClass::Kept => {
                    let templated_val =
                        template_plain_string(&header.value, &replacements, &mut used_params);
                    if content_type.is_none() && header.name.eq_ignore_ascii_case("content-type") {
                        content_type = Some(templated_val.clone());
                    }
                    kept_headers.push(FlowHeader {
                        name: header.name.trim().to_string(),
                        value: templated_val,
                    });
                }
            }
        }

        let mut templater = BodyTemplater {
            replacements: &replacements,
            used: &mut used_params,
            redacted: 0,
        };
        let body_template = entry
            .body
            .as_deref()
            .map(|body| templater.template(content_type.as_deref(), body));
        redacted_credential_count += templater.redacted;

        let step_id = format!("step_{}", steps.len() + 1);
        steps.push(FlowStep {
            id: step_id,
            method: entry.method.trim().to_ascii_uppercase(),
            url_template,
            headers: kept_headers,
            body_template,
            content_type,
            expected_status: entry.status,
        });
    }

    let mut params = Vec::new();
    for replacement in &replacements {
        if used_params.contains(&replacement.param_name) {
            params.push(FlowParam {
                name: replacement.param_name.clone(),
                required: true,
                default_value: None,
                description: None,
            });
        }
    }
    params.sort_by(|a, b| a.name.cmp(&b.name));

    Ok(FlowSpec {
        version: FLOW_SPEC_VERSION,
        name: name.into(),
        description: None,
        origin,
        params,
        steps,
        stripped_telemetry_count,
        redacted_credential_count,
    })
}

pub fn render_step(
    step: &FlowStep,
    params: &BTreeMap<String, String>,
) -> Result<RenderedStep, VantaError> {
    let url = render_template(&step.url_template, params, percent_encode_component)?;
    let parsed = Url::parse(&url).map_err(|err| {
        VantaError::with_detail(
            ErrorCode::InvalidArgument,
            format!("rendered step '{}' produced invalid URL", step.id),
            err.to_string(),
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(VantaError::new(
            ErrorCode::InvalidArgument,
            format!(
                "rendered step '{}' has unsupported URL scheme '{}'",
                step.id,
                parsed.scheme()
            ),
        ));
    }

    let mut headers = Vec::with_capacity(step.headers.len());
    for header in &step.headers {
        validate_header_name(&header.name)?;
        let rendered_value = render_template(&header.value, params, |v| v.to_string())?;
        validate_header_value(&header.name, &rendered_value)?;
        headers.push(FlowHeader {
            name: header.name.clone(),
            value: rendered_value,
        });
    }

    let body = match &step.body_template {
        Some(tpl) => {
            let content_type = headers
                .iter()
                .find(|h| h.name.eq_ignore_ascii_case("content-type"))
                .map(|h| h.value.as_str())
                .or(step.content_type.as_deref());
            Some(render_body(content_type, tpl, params)?)
        }
        None => None,
    };

    Ok(RenderedStep {
        step_id: step.id.clone(),
        method: step.method.clone(),
        url,
        headers,
        body,
    })
}

fn validate_header_name(name: &str) -> Result<(), VantaError> {
    if name.is_empty() {
        return Err(VantaError::new(
            ErrorCode::InvalidArgument,
            "header name must not be empty",
        ));
    }
    if name
        .bytes()
        .any(|b| b == b'\r' || b == b'\n' || b == b'\0' || b == b':' || b.is_ascii_whitespace())
    {
        return Err(VantaError::new(
            ErrorCode::InvalidArgument,
            format!("invalid header name '{name}': contains forbidden characters"),
        ));
    }
    Ok(())
}

fn validate_header_value(name: &str, value: &str) -> Result<(), VantaError> {
    if value
        .bytes()
        .any(|b| b == b'\r' || b == b'\n' || b == b'\0')
    {
        return Err(VantaError::new(
            ErrorCode::InvalidArgument,
            format!("CRLF/NUL header injection rejected for header '{name}'"),
        ));
    }
    Ok(())
}

pub(crate) fn render_template<F>(
    template: &str,
    params: &BTreeMap<String, String>,
    encode: F,
) -> Result<String, VantaError>
where
    F: Fn(&str) -> String,
{
    let mut out = String::with_capacity(template.len());
    let mut rest = template;

    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 2..];
        let Some(end) = after_open.find("}}") else {
            out.push_str(&rest[start..]);
            return Ok(out);
        };

        let param_name = after_open[..end].trim();
        if param_name.is_empty() {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "empty parameter placeholder '{{}}' in flow template",
            ));
        }

        let value = params.get(param_name).ok_or_else(|| {
            VantaError::new(
                ErrorCode::InvalidArgument,
                format!("missing required flow parameter '{param_name}'"),
            )
        })?;
        out.push_str(&encode(value));
        rest = &after_open[end + 2..];
    }

    out.push_str(rest);
    Ok(out)
}

fn build_replacements(typed_inputs: &[TypedInput]) -> Vec<Replacement> {
    let mut value_to_name: BTreeMap<String, String> = BTreeMap::new();
    let mut used_names: BTreeSet<String> = BTreeSet::new();
    let mut replacements = Vec::new();

    for (idx, input) in typed_inputs.iter().enumerate() {
        let char_len = input.value.chars().count();
        if char_len < MIN_TEMPLATE_INPUT_CHARS {
            continue;
        }
        if value_to_name.contains_key(&input.value) {
            continue;
        }

        let base = normalize_param_name(&input.name, idx + 1);
        let mut candidate = base.clone();
        let mut suffix = 2usize;
        while !used_names.insert(candidate.clone()) {
            candidate = format!("{base}_{suffix}");
            suffix += 1;
        }

        value_to_name.insert(input.value.clone(), candidate.clone());
        replacements.push(Replacement {
            param_name: candidate,
            value: input.value.clone(),
            char_len,
        });
    }

    replacements.sort_by(|a, b| {
        b.char_len
            .cmp(&a.char_len)
            .then_with(|| b.value.len().cmp(&a.value.len()))
            .then_with(|| a.param_name.cmp(&b.param_name))
    });
    replacements
}

fn normalize_param_name(hint: &str, fallback_idx: usize) -> String {
    let mut out = String::new();
    let mut prev_underscore = false;

    for ch in hint.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_underscore = false;
        } else if !prev_underscore && !out.is_empty() {
            out.push('_');
            prev_underscore = true;
        }
    }

    while out.ends_with('_') {
        out.pop();
    }

    if out.is_empty() {
        format!("param_{fallback_idx}")
    } else if out.as_bytes()[0].is_ascii_digit() {
        format!("param_{out}")
    } else {
        out
    }
}

fn extract_origin(url: &Url) -> String {
    let host = url.host_str().unwrap_or("");
    match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    }
}

pub(crate) fn template_plain_string(
    text: &str,
    replacements: &[Replacement],
    used: &mut BTreeSet<String>,
) -> String {
    if replacements.is_empty() || text.is_empty() {
        return text.to_string();
    }
    let (rendered, _) = template_with_encoder(text, replacements, used, |chunk| chunk.to_string());
    rendered
}

pub(crate) fn template_with_encoder<F>(
    text: &str,
    replacements: &[Replacement],
    used: &mut BTreeSet<String>,
    encode_literal: F,
) -> (String, bool)
where
    F: Fn(&str) -> String,
{
    let mut out = String::with_capacity(text.len());
    let mut literal_start = 0usize;
    let mut i = 0usize;
    let mut matched_any = false;

    while i < text.len() {
        let slice = &text[i..];
        if let Some(rep) = replacements.iter().find(|r| slice.starts_with(&r.value)) {
            if literal_start < i {
                out.push_str(&encode_literal(&text[literal_start..i]));
            }
            out.push_str("{{");
            out.push_str(&rep.param_name);
            out.push_str("}}");
            used.insert(rep.param_name.clone());
            matched_any = true;
            i += rep.value.len();
            literal_start = i;
        } else if let Some(ch) = slice.chars().next() {
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    if literal_start < text.len() {
        out.push_str(&encode_literal(&text[literal_start..]));
    }

    (out, matched_any)
}

fn template_url(
    redacted_url: &str,
    replacements: &[Replacement],
    used: &mut BTreeSet<String>,
) -> Result<String, VantaError> {
    let parsed = Url::parse(redacted_url).map_err(|err| {
        VantaError::with_detail(
            ErrorCode::InvalidArgument,
            format!("invalid URL '{redacted_url}'"),
            err.to_string(),
        )
    })?;

    if replacements.is_empty() {
        return Ok(parsed.to_string());
    }

    let mut result = extract_origin(&parsed);

    let raw_path = parsed.path();
    let mut path_out = String::with_capacity(raw_path.len());
    for (idx, seg) in raw_path.split('/').enumerate() {
        if idx > 0 {
            path_out.push('/');
        }
        if seg.is_empty() {
            continue;
        }
        let decoded = percent_decode(seg, false);
        let (templated, matched) =
            template_with_encoder(&decoded, replacements, used, percent_encode_component);
        if matched {
            path_out.push_str(&templated);
        } else {
            path_out.push_str(seg);
        }
    }
    result.push_str(&path_out);

    if parsed.query().is_some() {
        let mut first = true;
        for (key, value) in parsed.query_pairs() {
            result.push(if first { '?' } else { '&' });
            first = false;
            result.push_str(&percent_encode_component(&key));
            result.push('=');
            let (templated_val, _) =
                template_with_encoder(&value, replacements, used, percent_encode_component);
            result.push_str(&templated_val);
        }
    }

    Ok(result)
}

pub(crate) fn percent_decode(input: &str, plus_as_space: bool) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'+' if plus_as_space => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_flow_stripping_telemetry_redacting_credentials_and_templating_inputs() {
        let entries = vec![
            HarCaptureEntry {
                method: "POST".into(),
                url: "https://example.com/analytics/collect?v=2".into(),
                headers: vec![FlowHeader::new("Authorization", "Bearer secret")],
                body: Some("{\"ev\":\"click\"}".into()),
                status: Some(204),
                resource_type: Some("fetch".into()),
                timestamp_ms: Some(1000),
            },
            HarCaptureEntry {
                method: "post".into(),
                url: "https://user:pass@api.example.com/v1/search/hello%20world?q=hello+world&api_key=sk_secret&lang=en".into(),
                headers: vec![
                    FlowHeader::new("Authorization", "Bearer super-secret"),
                    FlowHeader::new("Cookie", "session=xyz"),
                    FlowHeader::new("X-CSRF-Token", "csrf-123"),
                    FlowHeader::new("X-Algolia-API-Key", "pub_algolia_123"),
                    FlowHeader::new("User-Agent", "Mozilla/5.0"),
                    FlowHeader::new("Sec-Fetch-Mode", "cors"),
                    FlowHeader::new("Host", "api.example.com"),
                    FlowHeader::new("Content-Type", "application/json"),
                    FlowHeader::new("X-Search-Term", "hello world"),
                ],
                body: Some(r#"{"query":"hello world","short":"ab"}"#.into()),
                status: Some(200),
                resource_type: Some("xhr".into()),
                timestamp_ms: Some(1010),
            },
        ];

        let inputs = vec![
            TypedInput::new("search query", "hello world"),
            TypedInput::new("too_short", "ab"),
        ];

        let spec = build_flow_from_capture("search_flow", &entries, &inputs).expect("valid flow");
        assert_eq!(spec.version, FLOW_SPEC_VERSION);
        assert_eq!(spec.name, "search_flow");
        assert_eq!(spec.origin.as_deref(), Some("https://api.example.com"));
        assert_eq!(spec.stripped_telemetry_count, 1);

        assert_eq!(spec.redacted_credential_count, 5);
        assert_eq!(spec.steps.len(), 1);
        assert_eq!(spec.params.len(), 1);
        assert_eq!(spec.params[0].name, "search_query");

        let step = &spec.steps[0];
        assert_eq!(step.method, "POST");
        assert_eq!(
            step.url_template,
            "https://api.example.com/v1/search/{{search_query}}?q={{search_query}}&lang=en"
        );
        assert_eq!(
            step.body_template.as_deref(),
            Some(r#"{"query":"{{search_query}}","short":"ab"}"#)
        );
        assert_eq!(step.headers.len(), 3);
        assert!(
            step.headers
                .iter()
                .any(|h| h.name == "X-Algolia-API-Key" && h.value == "pub_algolia_123")
        );
        assert!(
            step.headers
                .iter()
                .any(|h| h.name == "X-Search-Term" && h.value == "{{search_query}}")
        );

        let mut params = BTreeMap::new();
        params.insert("search_query".into(), "rust & async/await".into());
        let rendered = render_step(step, &params).expect("render succeeds");
        assert_eq!(
            rendered.url,
            "https://api.example.com/v1/search/rust%20%26%20async%2Fawait?q=rust%20%26%20async%2Fawait&lang=en"
        );

        assert_eq!(
            rendered.body.as_deref(),
            Some(r#"{"query":"rust & async/await","short":"ab"}"#)
        );
        assert!(
            rendered
                .headers
                .iter()
                .any(|h| h.name == "X-Search-Term" && h.value == "rust & async/await")
        );
    }

    #[test]
    fn rejects_crlf_and_nul_header_injection() {
        let step = FlowStep {
            id: "step_1".into(),
            method: "GET".into(),
            url_template: "https://api.example.com/items?q={{q}}".into(),
            headers: vec![FlowHeader::new("X-Custom", "{{q}}")],
            body_template: None,
            content_type: None,
            expected_status: Some(200),
        };

        for bad in [
            "ok\r\nX-Injected: evil",
            "ok\nX-Injected: evil",
            "ok\rX-Injected: evil",
            "ok\0null",
        ] {
            let mut params = BTreeMap::new();
            params.insert("q".into(), bad.into());
            let err = render_step(&step, &params).expect_err("must reject CRLF/NUL");
            assert_eq!(err.code, ErrorCode::InvalidArgument);
        }
    }

    #[test]
    fn render_step_is_immune_to_second_order_template_injection() {
        let step = FlowStep {
            id: "step_1".into(),
            method: "POST".into(),
            url_template: "https://api.example.com/echo?a={{a}}".into(),
            headers: vec![],
            body_template: Some("{{a}}|{{b}}".into()),
            content_type: None,
            expected_status: Some(200),
        };

        let mut params = BTreeMap::new();
        params.insert("a".into(), "{{b}}".into());
        params.insert("b".into(), "TOP_SECRET".into());

        let rendered = render_step(&step, &params).expect("render succeeds");
        assert_eq!(rendered.body.as_deref(), Some("{{b}}|TOP_SECRET"));
        assert_eq!(rendered.url, "https://api.example.com/echo?a=%7B%7Bb%7D%7D");
    }

    #[test]
    fn missing_parameter_returns_invalid_argument() {
        let step = FlowStep {
            id: "step_1".into(),
            method: "GET".into(),
            url_template: "https://api.example.com/search?q={{query}}".into(),
            headers: vec![],
            body_template: None,
            content_type: None,
            expected_status: None,
        };
        let err = render_step(&step, &BTreeMap::new()).expect_err("missing param");
        assert_eq!(err.code, ErrorCode::InvalidArgument);
    }
}
