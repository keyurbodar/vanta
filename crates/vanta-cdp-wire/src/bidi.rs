use crate::json::{self, Text, put, put_int, put_str};
use bytes::BytesMut;
use serde::Deserialize;
use serde_json::value::RawValue;
use std::borrow::Cow;
use vanta_proto::VantaError;

pub const MAX_COMMAND_ID: u64 = (1 << 53) - 1;

#[derive(Debug, Clone)]
pub struct BidiCommand<'a> {
    pub id: u64,
    pub method: Cow<'a, str>,

    pub params: &'a RawValue,
}

#[derive(Debug, Clone)]
pub struct BidiResponse<'a> {
    pub id: u64,
    pub result: &'a RawValue,
}

#[derive(Debug, Clone)]
pub struct BidiError<'a> {
    pub id: Option<u64>,
    pub error: Cow<'a, str>,
    pub message: Cow<'a, str>,
    pub stacktrace: Option<Cow<'a, str>>,
}

#[derive(Debug, Clone)]
pub struct BidiEvent<'a> {
    pub method: Cow<'a, str>,
    pub params: &'a RawValue,
}

#[derive(Debug, Clone)]
pub enum BidiMessage<'a> {
    Success(BidiResponse<'a>),
    Error(BidiError<'a>),
    Event(BidiEvent<'a>),
}

#[derive(Deserialize)]
struct CommandFrame<'a> {
    id: u64,
    #[serde(borrow)]
    method: Cow<'a, str>,
    #[serde(borrow)]
    params: &'a RawValue,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum FrameType {
    Success,
    Error,
    Event,
}

#[derive(Deserialize)]
struct RemoteFrame<'a> {
    r#type: FrameType,
    id: Option<u64>,
    #[serde(borrow)]
    result: Option<&'a RawValue>,
    #[serde(borrow)]
    error: Option<Text<'a>>,
    #[serde(borrow)]
    message: Option<Text<'a>>,
    #[serde(borrow)]
    stacktrace: Option<Text<'a>>,
    #[serde(borrow)]
    method: Option<Text<'a>>,
    #[serde(borrow)]
    params: Option<&'a RawValue>,
}

fn check_id(id: u64) -> Result<u64, VantaError> {
    if id <= MAX_COMMAND_ID {
        Ok(id)
    } else {
        Err(json::malformed("BiDi frame", "id exceeds js-uint"))
    }
}

impl<'a> BidiCommand<'a> {
    pub fn decode(frame: &'a [u8]) -> Result<Self, VantaError> {
        let CommandFrame { id, method, params } = json::decode("BiDi command", frame)?;
        if !params.get().starts_with('{') {
            return Err(json::malformed("BiDi command", "params is not an object"));
        }
        Ok(Self {
            id: check_id(id)?,
            method,
            params,
        })
    }

    pub fn encode_command_into(&self, buf: &mut BytesMut) {
        put(buf, r#"{"id":"#);
        put_int(buf, self.id);
        put(buf, r#","method":"#);
        put_str(buf, &self.method);
        put(buf, r#","params":"#);
        put(buf, self.params.get());
        put(buf, "}");
    }
}

impl<'a> BidiMessage<'a> {
    pub fn decode(frame: &'a [u8]) -> Result<Self, VantaError> {
        let raw: RemoteFrame<'a> = json::decode("BiDi message", frame)?;
        let id = raw.id.map(check_id).transpose()?;
        let missing = || json::malformed("BiDi message", "missing required field");
        Ok(match raw.r#type {
            FrameType::Success => Self::Success(BidiResponse {
                id: id.ok_or_else(missing)?,
                result: raw.result.ok_or_else(missing)?,
            }),
            FrameType::Error => Self::Error(BidiError {
                id,
                error: raw.error.ok_or_else(missing)?.0,
                message: raw.message.ok_or_else(missing)?.0,
                stacktrace: raw.stacktrace.map(|s| s.0),
            }),
            FrameType::Event => Self::Event(BidiEvent {
                method: raw.method.ok_or_else(missing)?.0,
                params: raw.params.ok_or_else(missing)?,
            }),
        })
    }

    pub fn encode_message_into(&self, buf: &mut BytesMut) {
        match self {
            Self::Success(response) => {
                put(buf, r#"{"type":"success","id":"#);
                put_int(buf, response.id);
                put(buf, r#","result":"#);
                put(buf, response.result.get());
            }
            Self::Error(error) => {
                put(buf, r#"{"type":"error","id":"#);
                match error.id {
                    Some(id) => put_int(buf, id),
                    None => put(buf, "null"),
                }
                put(buf, r#","error":"#);
                put_str(buf, &error.error);
                put(buf, r#","message":"#);
                put_str(buf, &error.message);
                if let Some(stacktrace) = &error.stacktrace {
                    put(buf, r#","stacktrace":"#);
                    put_str(buf, stacktrace);
                }
            }
            Self::Event(event) => {
                put(buf, r#"{"type":"event","method":"#);
                put_str(buf, &event.method);
                put(buf, r#","params":"#);
                put(buf, event.params.get());
            }
        }
        put(buf, "}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_round_trip_byte_for_byte() {
        for frame in [
            r#"{"type":"success","id":1,"result":{"context":"c"}}"#,
            r#"{"type":"error","id":null,"error":"invalid argument","message":"bad"}"#,
            r#"{"type":"error","id":2,"error":"no such frame","message":"m","stacktrace":"s"}"#,
            r#"{"type":"event","method":"log.entryAdded","params":{}}"#,
        ] {
            let message = BidiMessage::decode(frame.as_bytes()).expect(frame);
            let mut buf = BytesMut::new();
            message.encode_message_into(&mut buf);
            assert_eq!(&buf[..], frame.as_bytes());
        }
    }

    #[test]
    fn invalid_frames_are_rejected() {
        for frame in [
            r#"{"id":1,"method":"session.status"}"#,
            r#"{"id":1,"method":"session.status","params":[]}"#,
            r#"{"id":-1,"method":"session.status","params":{}}"#,
            r#"{"id":9007199254740992,"method":"session.status","params":{}}"#,
        ] {
            assert!(BidiCommand::decode(frame.as_bytes()).is_err(), "{frame}");
        }
        for frame in [
            r#"{"id":1,"result":{}}"#,
            r#"{"type":"success","result":{}}"#,
            r#"{"type":"event","method":"a.b"}"#,
        ] {
            assert!(BidiMessage::decode(frame.as_bytes()).is_err(), "{frame}");
        }
    }
}
