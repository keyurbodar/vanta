use crate::json::{self, Text, put, put_int, put_str};
use bytes::BytesMut;
use serde::Deserialize;
use serde_json::value::RawValue;
use std::borrow::Cow;
use vanta_proto::VantaError;

pub type CallId = i64;

#[derive(Debug, Clone)]
pub struct CdpRequest<'a> {
    pub id: CallId,
    pub method: Cow<'a, str>,
    pub params: Option<&'a RawValue>,
    pub session_id: Option<Cow<'a, str>>,
}

#[derive(Debug, Clone)]
pub struct CdpResponse<'a> {
    pub id: CallId,
    pub outcome: Result<&'a RawValue, CdpError<'a>>,
    pub session_id: Option<Cow<'a, str>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CdpError<'a> {
    pub code: i64,
    #[serde(borrow)]
    pub message: Cow<'a, str>,
    #[serde(borrow, default)]
    pub data: Option<&'a RawValue>,
}

#[derive(Debug, Clone)]
pub struct CdpEvent<'a> {
    pub method: Cow<'a, str>,
    pub params: Option<&'a RawValue>,
    pub session_id: Option<Cow<'a, str>>,
}

#[derive(Debug, Clone)]
pub enum CdpMessage<'a> {
    Request(CdpRequest<'a>),
    Response(CdpResponse<'a>),
    Event(CdpEvent<'a>),
}

#[derive(Deserialize)]
struct Envelope<'a> {
    id: Option<CallId>,
    #[serde(borrow)]
    method: Option<Text<'a>>,
    #[serde(borrow)]
    params: Option<&'a RawValue>,
    #[serde(borrow)]
    result: Option<&'a RawValue>,
    #[serde(borrow)]
    error: Option<CdpError<'a>>,
    #[serde(borrow, rename = "sessionId")]
    session_id: Option<Text<'a>>,
}

impl<'a> CdpMessage<'a> {
    pub fn decode(frame: &'a [u8]) -> Result<Self, VantaError> {
        let envelope: Envelope<'a> = json::decode("CDP frame", frame)?;
        let session_id = envelope.session_id.map(|s| s.0);
        let params = envelope.params;
        match (
            envelope.id,
            envelope.method,
            envelope.result,
            envelope.error,
        ) {
            (Some(id), Some(method), None, None) => Ok(Self::Request(CdpRequest {
                id,
                method: method.0,
                params,
                session_id,
            })),
            (None, Some(method), None, None) => Ok(Self::Event(CdpEvent {
                method: method.0,
                params,
                session_id,
            })),
            (Some(id), None, Some(result), None) => Ok(Self::Response(CdpResponse {
                id,
                outcome: Ok(result),
                session_id,
            })),
            (Some(id), None, None, Some(error)) => Ok(Self::Response(CdpResponse {
                id,
                outcome: Err(error),
                session_id,
            })),
            _ => Err(json::malformed(
                "CDP frame",
                "not exactly one of request, response or event",
            )),
        }
    }
}

impl CdpRequest<'_> {
    pub fn encode_request_into(&self, buf: &mut BytesMut) {
        put(buf, r#"{"id":"#);
        put_int(buf, self.id);
        put(buf, r#","method":"#);
        put_str(buf, &self.method);
        put_raw_field(buf, r#","params":"#, self.params);
        end_frame(buf, self.session_id.as_deref());
    }
}

impl CdpResponse<'_> {
    pub fn encode_response_into(&self, buf: &mut BytesMut) {
        put(buf, r#"{"id":"#);
        put_int(buf, self.id);
        match &self.outcome {
            Ok(result) => put_raw_field(buf, r#","result":"#, Some(result)),
            Err(error) => {
                put(buf, r#","error":{"code":"#);
                put_int(buf, error.code);
                put(buf, r#","message":"#);
                put_str(buf, &error.message);
                put_raw_field(buf, r#","data":"#, error.data);
                put(buf, "}");
            }
        }
        end_frame(buf, self.session_id.as_deref());
    }
}

impl CdpEvent<'_> {
    pub fn encode_event_into(&self, buf: &mut BytesMut) {
        put(buf, r#"{"method":"#);
        put_str(buf, &self.method);
        put_raw_field(buf, r#","params":"#, self.params);
        end_frame(buf, self.session_id.as_deref());
    }
}

pub fn encode_attach_to_target_into(
    buf: &mut BytesMut,
    id: CallId,
    parent_session: Option<&str>,
    target_id: &str,
) {
    put(buf, r#"{"id":"#);
    put_int(buf, id);
    put(
        buf,
        r#","method":"Target.attachToTarget","params":{"targetId":"#,
    );
    put_str(buf, target_id);
    put(buf, r#","flatten":true}"#);
    end_frame(buf, parent_session);
}

pub(crate) fn encode_attach_to_browser_into(buf: &mut BytesMut, id: CallId) {
    put(buf, r#"{"id":"#);
    put_int(buf, id);
    put(buf, r#","method":"Target.attachToBrowserTarget"}"#);
}

pub(crate) fn encode_detach_into(buf: &mut BytesMut, id: CallId, session_id: &str) {
    put(buf, r#"{"id":"#);
    put_int(buf, id);
    put(
        buf,
        r#","method":"Target.detachFromTarget","params":{"sessionId":"#,
    );
    put_str(buf, session_id);
    put(buf, "}}");
}

fn put_raw_field(buf: &mut BytesMut, key: &str, value: Option<&RawValue>) {
    if let Some(value) = value {
        put(buf, key);
        put(buf, value.get());
    }
}

fn end_frame(buf: &mut BytesMut, session_id: Option<&str>) {
    if let Some(session_id) = session_id {
        put(buf, r#","sessionId":"#);
        put_str(buf, session_id);
    }
    put(buf, "}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_borrows_unescaped_strings() {
        let frame = br#"{"id":1,"method":"Page.navigate","params":{"url":"x"},"sessionId":"S"}"#;
        let Ok(CdpMessage::Request(request)) = CdpMessage::decode(frame) else {
            panic!("expected a request");
        };
        assert!(matches!(request.method, Cow::Borrowed("Page.navigate")));
        assert!(matches!(request.session_id, Some(Cow::Borrowed("S"))));
        let mut buf = BytesMut::new();
        request.encode_request_into(&mut buf);
        assert_eq!(&buf[..], frame);
    }

    #[test]
    fn decode_keeps_error_data_and_negative_ids() {
        let frame =
            br#"{"id":-9999,"error":{"code":-32602,"message":"bad","data":"url: missing"}}"#;
        let Ok(CdpMessage::Response(response)) = CdpMessage::decode(frame) else {
            panic!("expected a response");
        };
        assert_eq!(response.id, -9999);
        let mut buf = BytesMut::new();
        response.encode_response_into(&mut buf);
        assert_eq!(&buf[..], frame);
    }

    #[test]
    fn decode_rejects_ambiguous_frames() {
        for frame in [
            r#"{}"#,
            r#"{"id":1}"#,
            r#"{"id":1,"result":{},"error":{"code":1,"message":""}}"#,
            r#"{"id":1,"method":"A.b","result":{}}"#,
            r#"{"id":1,"method":"A.b","method":"Input.insertText"}"#,
            r#"{"id":1.5,"method":"A.b"}"#,
            r#"[]"#,
            r#"{"id":1,"method":"A.b"} x"#,
        ] {
            assert!(CdpMessage::decode(frame.as_bytes()).is_err(), "{frame}");
        }
    }

    #[test]
    fn attach_is_always_flat() {
        let mut buf = BytesMut::new();
        encode_attach_to_target_into(&mut buf, 4, Some("root"), "T\"1");
        assert_eq!(
            &buf[..],
            br#"{"id":4,"method":"Target.attachToTarget","params":{"targetId":"T\"1","flatten":true},"sessionId":"root"}"#
        );
    }
}
