use crate::json::{self, Text, put, put_str};
use bytes::BytesMut;
use serde::Deserialize;
use serde_json::value::RawValue;
use std::borrow::Cow;
use vanta_proto::{ErrorCode, VantaError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HttpMethod {
    Get,
    Post,
    Delete,
}

impl HttpMethod {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Delete => "DELETE",
        }
    }

    pub fn parse(method: &str) -> Option<Self> {
        match method {
            "GET" => Some(Self::Get),
            "POST" => Some(Self::Post),
            "DELETE" => Some(Self::Delete),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WebDriverRequest<'a> {
    pub method: HttpMethod,
    pub session_id: Option<&'a str>,

    pub endpoint: &'a str,

    pub body: Option<&'a RawValue>,
}

fn is_path(text: &str) -> bool {
    text.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b':' | b'%' | b'/')
    })
}

impl<'a> WebDriverRequest<'a> {
    pub fn decode(method: &str, target: &'a str, body: &'a [u8]) -> Result<Self, VantaError> {
        let bad = |detail| json::malformed("WebDriver request", detail);
        let method = HttpMethod::parse(method).ok_or_else(|| bad("unsupported HTTP method"))?;
        let path = target
            .strip_prefix('/')
            .ok_or_else(|| bad("target is not absolute"))?;
        let (session_id, endpoint) = match path.strip_prefix("session/") {
            Some(rest) => {
                let (id, endpoint) = rest.split_once('/').unwrap_or((rest, ""));
                (Some(id), endpoint)
            }
            None => (None, path),
        };
        let body = match method {
            HttpMethod::Post => Some(json::decode("WebDriver body", body)?),
            HttpMethod::Get | HttpMethod::Delete => None,
        };
        let request = Self {
            method,
            session_id,
            endpoint,
            body,
        };
        request.validate()?;
        Ok(request)
    }

    pub fn encode_request_into(
        &self,
        target: &mut BytesMut,
        body: &mut BytesMut,
    ) -> Result<(), VantaError> {
        self.validate()?;
        if let Some(id) = self.session_id {
            put(target, "/session/");
            put(target, id);
        }
        if !self.endpoint.is_empty() {
            put(target, "/");
            put(target, self.endpoint);
        }
        if self.method == HttpMethod::Post {
            put(body, self.body.map_or("{}", RawValue::get));
        }
        Ok(())
    }

    fn validate(&self) -> Result<(), VantaError> {
        let detail = if self
            .session_id
            .is_some_and(|id| id.is_empty() || id.contains('/') || !is_path(id))
        {
            "invalid session id"
        } else if !is_path(self.endpoint) || self.endpoint.starts_with('/') {
            "invalid endpoint"
        } else if self.session_id.is_none() && !matches!(self.endpoint, "status" | "session") {
            "endpoint requires a session"
        } else if self.body.is_some_and(|b| !b.get().starts_with('{')) {
            "body is not an object"
        } else if self.body.is_some() && self.method != HttpMethod::Post {
            "only POST carries a body"
        } else {
            return Ok(());
        };
        Err(json::malformed("WebDriver request", detail))
    }
}

#[derive(Debug, Clone)]
pub struct WebDriverError<'a> {
    pub error: Cow<'a, str>,
    pub message: Cow<'a, str>,
    pub stacktrace: Cow<'a, str>,
    pub data: Option<&'a RawValue>,
}

#[derive(Debug, Clone)]
pub enum WebDriverResponse<'a> {
    Success(&'a RawValue),
    Error(WebDriverError<'a>),
}

#[derive(Deserialize)]
struct Reply<T> {
    value: T,
}

#[derive(Deserialize)]
struct ErrorValue<'a> {
    #[serde(borrow)]
    error: Cow<'a, str>,
    #[serde(borrow)]
    message: Cow<'a, str>,
    #[serde(borrow)]
    stacktrace: Option<Text<'a>>,
    #[serde(borrow)]
    data: Option<&'a RawValue>,
}

impl<'a> WebDriverResponse<'a> {
    pub fn decode(status: u16, body: &'a [u8]) -> Result<Self, VantaError> {
        if status == 200 {
            let reply: Reply<&'a RawValue> = json::decode("WebDriver response", body)?;
            return Ok(Self::Success(reply.value));
        }
        let reply: Reply<ErrorValue<'a>> = json::decode("WebDriver error", body)?;
        Ok(Self::Error(WebDriverError {
            error: reply.value.error,
            message: reply.value.message,
            stacktrace: reply.value.stacktrace.map(|s| s.0).unwrap_or_default(),
            data: reply.value.data,
        }))
    }

    pub fn encode_response_into(&self, buf: &mut BytesMut) -> u16 {
        put(buf, r#"{"value":"#);
        let status = match self {
            Self::Success(value) => {
                put(buf, value.get());
                200
            }
            Self::Error(error) => {
                put(buf, r#"{"error":"#);
                put_str(buf, &error.error);
                put(buf, r#","message":"#);
                put_str(buf, &error.message);
                put(buf, r#","stacktrace":"#);
                put_str(buf, &error.stacktrace);
                if let Some(data) = error.data {
                    put(buf, r#","data":"#);
                    put(buf, data.get());
                }
                put(buf, "}");
                webdriver_status(&error.error)
            }
        };
        put(buf, "}");
        status
    }
}

pub fn webdriver_status(error: &str) -> u16 {
    match error {
        "element click intercepted"
        | "element not interactable"
        | "insecure certificate"
        | "invalid argument"
        | "invalid cookie domain"
        | "invalid element state"
        | "invalid selector" => 400,
        "detached shadow root"
        | "invalid session id"
        | "no such alert"
        | "no such cookie"
        | "no such element"
        | "no such frame"
        | "no such shadow root"
        | "no such window"
        | "stale element reference"
        | "unknown command" => 404,
        "unknown method" => 405,
        _ => 500,
    }
}

pub fn webdriver_error_code(error: &str) -> ErrorCode {
    match error {
        "timeout" | "script timeout" => ErrorCode::Timeout,
        "session not created" => ErrorCode::NotReady,
        "unknown command" | "unknown method" | "unsupported operation" => {
            ErrorCode::UnsupportedByEngine
        }
        "invalid session id" | "stale element reference" | "detached shadow root" => {
            ErrorCode::NotFound
        }
        _ if error.starts_with("no such ") => ErrorCode::NotFound,
        _ if webdriver_status(error) == 400 => ErrorCode::InvalidArgument,
        _ => ErrorCode::Internal,
    }
}

#[derive(Debug, Clone)]
pub struct NewSession<'a> {
    pub session_id: Cow<'a, str>,
    pub capabilities: &'a RawValue,

    pub web_socket_url: Option<Cow<'a, str>>,
}

impl<'a> NewSession<'a> {
    pub fn decode(value: &'a RawValue) -> Result<Self, VantaError> {
        #[derive(Deserialize)]
        struct Value<'a> {
            #[serde(borrow, rename = "sessionId")]
            session_id: Cow<'a, str>,
            #[serde(borrow)]
            capabilities: &'a RawValue,
        }
        #[derive(Deserialize)]
        struct Capabilities<'a> {
            #[serde(borrow, rename = "webSocketUrl")]
            web_socket_url: Option<Text<'a>>,
        }
        let value: Value<'a> = json::decode("New Session value", value.get().as_bytes())?;
        let capabilities: Capabilities<'a> =
            json::decode("capabilities", value.capabilities.get().as_bytes())?;
        Ok(Self {
            session_id: value.session_id,
            capabilities: value.capabilities,
            web_socket_url: capabilities.web_socket_url.map(|s| s.0),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_round_trip() {
        for (method, target, body) in [
            ("GET", "/status", ""),
            ("POST", "/session", r#"{"capabilities":{}}"#),
            ("DELETE", "/session/abc", ""),
            ("POST", "/session/abc/element/e%201/click", "{}"),
        ] {
            let request =
                WebDriverRequest::decode(method, target, body.as_bytes()).expect("valid request");
            let (mut path, mut out) = (BytesMut::new(), BytesMut::new());
            request
                .encode_request_into(&mut path, &mut out)
                .expect("encodable");
            assert_eq!(request.method.as_str(), method);
            assert_eq!(&path[..], target.as_bytes());
            assert_eq!(&out[..], body.as_bytes());
        }
    }

    #[test]
    fn invalid_requests_are_rejected() {
        for (method, target, body) in [
            ("PUT", "/status", ""),
            ("GET", "status", ""),
            ("GET", "/other", ""),
            ("GET", "/session//url", ""),
            ("GET", "/session/a/url?x", ""),
            ("GET", "/session/a/url\r\nHost: evil", ""),
            ("POST", "/session/a/url", ""),
            ("POST", "/session/a/url", "[]"),
        ] {
            assert!(
                WebDriverRequest::decode(method, target, body.as_bytes()).is_err(),
                "{method} {target}"
            );
        }
    }

    #[test]
    fn responses_round_trip_with_spec_status() {
        for (status, body) in [
            (200, r#"{"value":null}"#),
            (
                404,
                r#"{"value":{"error":"no such alert","message":"m","stacktrace":"","data":{"text":"t"}}}"#,
            ),
        ] {
            let response =
                WebDriverResponse::decode(status, body.as_bytes()).expect("valid response");
            let mut buf = BytesMut::new();
            assert_eq!(response.encode_response_into(&mut buf), status);
            assert_eq!(&buf[..], body.as_bytes());
        }
    }

    #[test]
    fn new_session_exposes_bidi_url() {
        let body =
            br#"{"value":{"sessionId":"s","capabilities":{"webSocketUrl":"ws://h/session/s"}}}"#;
        let Ok(WebDriverResponse::Success(value)) = WebDriverResponse::decode(200, body) else {
            panic!("expected success");
        };
        let session = NewSession::decode(value).expect("valid session");
        assert_eq!(session.session_id, "s");
        assert_eq!(session.web_socket_url.as_deref(), Some("ws://h/session/s"));
    }

    #[test]
    fn error_strings_map_to_shared_codes() {
        for (error, code) in [
            ("no such element", ErrorCode::NotFound),
            ("invalid selector", ErrorCode::InvalidArgument),
            ("script timeout", ErrorCode::Timeout),
            ("unknown command", ErrorCode::UnsupportedByEngine),
            ("unknown error", ErrorCode::Internal),
        ] {
            assert_eq!(webdriver_error_code(error), code);
        }
    }
}
