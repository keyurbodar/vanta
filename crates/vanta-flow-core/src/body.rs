use crate::classify::is_secret_body_key;
use crate::template::{
    Replacement, percent_decode, percent_encode_component, render_template, template_plain_string,
    template_with_encoder,
};
use serde::de::IgnoredAny;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use vanta_proto::{ErrorCode, VantaError};

pub const REDACTED_PLACEHOLDER: &str = "REDACTED";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyKind {
    Json,
    Form,
    Other,
}

fn body_kind(content_type: Option<&str>, body: &str) -> BodyKind {
    let content_type = content_type.map(str::to_ascii_lowercase);
    match content_type.as_deref() {
        Some(ct) if ct.contains("json") => BodyKind::Json,
        _ if is_json_document(body) => BodyKind::Json,
        Some(ct) if ct.contains("application/x-www-form-urlencoded") => BodyKind::Form,
        None if is_form_shaped(body) => BodyKind::Form,
        _ => BodyKind::Other,
    }
}

fn is_form_shaped(body: &str) -> bool {
    !body.contains(char::is_whitespace) && body.split('&').all(|pair| pair.contains('='))
}

fn is_json_document(text: &str) -> bool {
    let mut probe = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, _, after)) = split_slot(rest) {
        probe.push_str(before);
        probe.push('0');
        rest = after;
    }
    probe.push_str(rest);
    probe.trim_start().starts_with(['{', '['])
        && probe.contains('"')
        && serde_json::Deserializer::from_str(&probe)
            .into_iter::<IgnoredAny>()
            .all(|value| value.is_ok())
}

fn split_slot(text: &str) -> Option<(&str, &str, &str)> {
    let start = text.find("{{")?;
    let end = start + 2 + text[start + 2..].find("}}")? + 2;
    Some((&text[..start], &text[start..end], &text[end..]))
}

fn json_string_end(text: &str, open: usize) -> usize {
    let bytes = text.as_bytes();
    let mut i = open + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return i,
            b'\\' => i += 2,
            _ => i += 1,
        }
    }
    bytes.len()
}

fn json_escape(value: &str) -> String {
    let quoted = Value::from(value).to_string();
    quoted[1..quoted.len() - 1].to_string()
}

fn json_unescape(inner: &str) -> Option<String> {
    serde_json::from_str(&format!("\"{inner}\"")).ok()
}

pub(crate) struct BodyTemplater<'a> {
    pub(crate) replacements: &'a [Replacement],
    pub(crate) used: &'a mut BTreeSet<String>,
    pub(crate) redacted: usize,
}

struct JsonContainer {
    is_object: bool,

    secret: bool,
}

impl BodyTemplater<'_> {
    pub(crate) fn template(&mut self, content_type: Option<&str>, body: &str) -> String {
        match body_kind(content_type, body) {
            BodyKind::Json => self.json(body),
            BodyKind::Form => self.form(body),
            BodyKind::Other => template_plain_string(body, self.replacements, self.used),
        }
    }

    fn whole_slot(&mut self, value: &str) -> Option<String> {
        let replacement = self.replacements.iter().find(|r| r.value == value)?;
        self.used.insert(replacement.param_name.clone());
        Some(format!("{{{{{}}}}}", replacement.param_name))
    }

    fn secret(&mut self, value: &str) -> String {
        self.whole_slot(value).unwrap_or_else(|| {
            self.redacted += 1;
            REDACTED_PLACEHOLDER.to_string()
        })
    }

    fn json(&mut self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut stack: Vec<JsonContainer> = Vec::new();
        let mut at_key = false;
        let mut key_is_secret = false;
        let mut i = 0;

        while let Some(ch) = text[i..].chars().next() {
            let secret = key_is_secret || stack.last().is_some_and(|c| c.secret);
            match ch {
                '{' | '[' => {
                    let is_object = ch == '{';
                    stack.push(JsonContainer { is_object, secret });
                    at_key = is_object;
                    key_is_secret = false;
                }
                '}' | ']' => {
                    stack.pop();
                    at_key = false;
                    key_is_secret = false;
                }
                ',' => {
                    at_key = stack.last().is_some_and(|c| c.is_object);
                    key_is_secret = false;
                }
                ':' => at_key = false,
                '"' => {
                    let end = json_string_end(text, i).min(text.len());
                    let inner = &text[i + 1..end];
                    let decoded = json_unescape(inner);
                    let value = decoded.as_deref().unwrap_or(inner);
                    out.push('"');
                    if at_key {
                        key_is_secret = is_secret_body_key(value);
                        out.push_str(&self.json_text(inner, value));
                    } else if secret && !value.is_empty() {
                        out.push_str(&self.secret(value));
                    } else if is_json_document(value) {
                        out.push_str(&json_escape(&self.json(value)));
                    } else {
                        out.push_str(&self.json_text(inner, value));
                    }
                    if end < text.len() {
                        out.push('"');
                    }
                    i = (end + 1).min(text.len());
                    continue;
                }
                c if c.is_whitespace() => {}
                _ => {
                    let len = text[i..]
                        .find(|c: char| c.is_whitespace() || "{}[],:\"".contains(c))
                        .unwrap_or(text.len() - i);
                    let token = &text[i..i + len];
                    if secret && !matches!(token, "true" | "false" | "null") {
                        match self.whole_slot(token) {
                            Some(slot) => out.push_str(&slot),
                            None => {
                                self.redacted += 1;
                                out.push_str(&format!("\"{REDACTED_PLACEHOLDER}\""));
                            }
                        }
                    } else {
                        let slot = self.whole_slot(token);
                        out.push_str(slot.as_deref().unwrap_or(token));
                    }
                    i += len;
                    continue;
                }
            }
            out.push(ch);
            i += ch.len_utf8();
        }
        out
    }

    fn json_text(&mut self, raw: &str, decoded: &str) -> String {
        let (templated, matched) =
            template_with_encoder(decoded, self.replacements, self.used, json_escape);
        if matched { templated } else { raw.to_string() }
    }

    fn form(&mut self, body: &str) -> String {
        let pairs: Vec<String> = body
            .split('&')
            .map(|pair| {
                let Some((raw_key, raw_value)) = pair.split_once('=') else {
                    return template_plain_string(pair, self.replacements, self.used);
                };
                let value = percent_decode(raw_value, true);
                let value = if is_secret_body_key(&percent_decode(raw_key, true)) {
                    if value.is_empty() {
                        value
                    } else {
                        self.secret(&value)
                    }
                } else if is_json_document(&value) {
                    encode_around_slots(&self.json(&value))
                } else {
                    let (templated, matched) = template_with_encoder(
                        &value,
                        self.replacements,
                        self.used,
                        percent_encode_component,
                    );
                    if matched {
                        templated
                    } else {
                        raw_value.to_string()
                    }
                };
                format!("{raw_key}={value}")
            })
            .collect();
        pairs.join("&")
    }
}

fn encode_around_slots(template: &str) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some((before, slot, after)) = split_slot(rest) {
        out.push_str(&percent_encode_component(before));
        out.push_str(slot);
        rest = after;
    }
    out.push_str(&percent_encode_component(rest));
    out
}

pub(crate) fn render_body(
    content_type: Option<&str>,
    template: &str,
    params: &BTreeMap<String, String>,
) -> Result<String, VantaError> {
    match body_kind(content_type, template) {
        BodyKind::Json => render_json(template, params),
        BodyKind::Form => render_form(template, params),
        BodyKind::Other => render_template(template, params, str::to_string),
    }
}

fn render_form(template: &str, params: &BTreeMap<String, String>) -> Result<String, VantaError> {
    let mut pairs = Vec::new();
    for pair in template.split('&') {
        if let Some((key, value)) = pair.split_once('=') {
            let decoded = percent_decode(value, true);
            if value.contains("{{") && is_json_document(&decoded) {
                let key = render_template(key, params, percent_encode_component)?;
                let value = percent_encode_component(&render_json(&decoded, params)?);
                pairs.push(format!("{key}={value}"));
                continue;
            }
        }
        pairs.push(render_template(pair, params, percent_encode_component)?);
    }
    Ok(pairs.join("&"))
}

fn render_json(template: &str, params: &BTreeMap<String, String>) -> Result<String, VantaError> {
    let is_whole_body =
        split_slot(template.trim()).is_some_and(|(before, _, after)| (before, after) == ("", ""));

    let mut out = String::with_capacity(template.len());
    let mut i = 0;
    while let Some(ch) = template[i..].chars().next() {
        if ch == '"' {
            let end = json_string_end(template, i).min(template.len());
            out.push('"');
            out.push_str(&render_json_string(&template[i + 1..end], params)?);
            if end < template.len() {
                out.push('"');
            }
            i = (end + 1).min(template.len());
        } else if let Some(("", slot, _)) = split_slot(&template[i..]) {
            out.push_str(&render_template(slot, params, |value| {
                json_value(value, is_whole_body)
            })?);
            i += slot.len();
        } else {
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    Ok(out)
}

fn render_json_string(
    inner: &str,
    params: &BTreeMap<String, String>,
) -> Result<String, VantaError> {
    if !inner.contains("{{") {
        return Ok(inner.to_string());
    }

    if let Some(nested) = json_unescape(inner).filter(|text| is_json_document(text)) {
        return Ok(json_escape(&render_json(&nested, params)?));
    }

    let mut rest = inner;
    while let Some((before, _, after)) = split_slot(rest) {
        let backslashes = before.bytes().rev().take_while(|b| *b == b'\\').count();
        if backslashes % 2 == 1 {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "flow template has a backslash right before a placeholder in a JSON string",
            ));
        }
        rest = after;
    }
    render_template(inner, params, json_escape)
}

fn json_value(value: &str, allow_containers: bool) -> String {
    match serde_json::from_str::<Value>(value) {
        Ok(Value::Object(_) | Value::Array(_)) if !allow_containers => {
            Value::from(value).to_string()
        }
        Ok(_) => value.to_string(),
        Err(_) => Value::from(value).to_string(),
    }
}
