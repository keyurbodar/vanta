use crate::protocol::{
    MeshDatagram, MeshLiveViewFrame, MeshRequest, MeshResponse, ProfileDeltaChunk,
};
use crate::protocol::{ProfileDeltaMeta, ScreencastFragment};
use bytes::{Buf, BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::borrow::Cow;
use thiserror::Error;
use vanta_proto::{ErrorCode, VantaError};

pub const MAX_MESH_FRAME_BYTES: usize = 16 * 1024 * 1024;

pub const FRAME_PREFIX_LEN: usize = 4;

const SCREENCAST_FIXED_LEN: usize = 2 + 2 + 8 + 8 + 1 + 1;
const FLAG_KEYFRAME: u8 = 1;

mod kind {
    pub const REQ_EXEC: u8 = 0x01;
    pub const REQ_REGISTER: u8 = 0x02;
    pub const REQ_HEARTBEAT: u8 = 0x03;
    pub const REQ_PUSH_DELTA: u8 = 0x04;
    pub const REQ_PULL_DELTA: u8 = 0x05;
    pub const REQ_CREATE_SESSION: u8 = 0x06;
    pub const REQ_CLOSE_SESSION: u8 = 0x07;
    pub const LIVE_VIEW_OPEN: u8 = 0x20;
    pub const LIVE_VIEW_OPENED: u8 = 0x21;
    pub const DGRAM_SCREENCAST: u8 = 0x40;
    pub const DGRAM_HEARTBEAT: u8 = 0x41;
    pub const RESP_EXEC: u8 = 0x81;
    pub const RESP_REGISTER: u8 = 0x82;
    pub const RESP_HEARTBEAT: u8 = 0x83;
    pub const RESP_PUSH_DELTA: u8 = 0x84;
    pub const RESP_PULL_DELTA: u8 = 0x85;
    pub const RESP_SESSION_CREATED: u8 = 0x86;
    pub const RESP_SESSION_CLOSED: u8 = 0x87;
    pub const RESP_ERROR: u8 = 0xff;
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FrameError {
    #[error("frame of {0} bytes exceeds the {MAX_MESH_FRAME_BYTES} byte limit")]
    Oversized(usize),
    #[error("truncated frame: need {needed} bytes, have {available}")]
    Truncated { needed: usize, available: usize },
    #[error("{0} unexpected bytes after frame")]
    TrailingBytes(usize),
    #[error("unknown frame kind {0:#04x}")]
    UnknownKind(u8),
    #[error("malformed frame: {0}")]
    Malformed(&'static str),
    #[error("invalid frame JSON: {0}")]
    Json(String),
}

impl From<FrameError> for VantaError {
    fn from(error: FrameError) -> Self {
        let code = match error {
            FrameError::Oversized(_) => ErrorCode::LimitExceeded,
            _ => ErrorCode::InvalidArgument,
        };
        VantaError::new(code, error.to_string())
    }
}

#[derive(Serialize, Deserialize)]
struct SessionCreatedWire<'a> {
    session_id: Cow<'a, str>,
    ready: bool,
}

#[derive(Serialize, Deserialize)]
struct SessionClosedWire<'a> {
    session_id: Cow<'a, str>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MeshFrame {
    Request(MeshRequest),
    Response(MeshResponse),
    LiveView(MeshLiveViewFrame),
    Datagram(MeshDatagram),
}

impl MeshFrame {
    pub fn encode(&self) -> Result<Bytes, FrameError> {
        use MeshRequest as Req;
        use MeshResponse as Resp;
        match self {
            Self::Request(Req::ExecCommand(v)) => encode_json(kind::REQ_EXEC, v),
            Self::Request(Req::RegisterNode(v)) => encode_json(kind::REQ_REGISTER, v),
            Self::Request(Req::Heartbeat(v)) => encode_json(kind::REQ_HEARTBEAT, v),
            Self::Request(Req::PushProfileDelta(v)) => encode_delta(kind::REQ_PUSH_DELTA, v),
            Self::Request(Req::PullProfileDelta(v)) => encode_json(kind::REQ_PULL_DELTA, v),
            Self::Request(Req::CreateSession(v)) => encode_json(kind::REQ_CREATE_SESSION, v),
            Self::Request(Req::CloseSession(v)) => encode_json(kind::REQ_CLOSE_SESSION, v),
            Self::Response(Resp::ExecCommand(v)) => encode_json(kind::RESP_EXEC, v),
            Self::Response(Resp::RegisterNode(v)) => encode_json(kind::RESP_REGISTER, v),
            Self::Response(Resp::Heartbeat(v)) => encode_json(kind::RESP_HEARTBEAT, v),
            Self::Response(Resp::PushProfileDelta(v)) => encode_json(kind::RESP_PUSH_DELTA, v),
            Self::Response(Resp::PullProfileDelta(v)) => encode_delta(kind::RESP_PULL_DELTA, v),
            Self::Response(Resp::SessionCreated { session_id, ready }) => encode_json(
                kind::RESP_SESSION_CREATED,
                &SessionCreatedWire {
                    session_id: session_id.into(),
                    ready: *ready,
                },
            ),
            Self::Response(Resp::SessionClosed { session_id }) => encode_json(
                kind::RESP_SESSION_CLOSED,
                &SessionClosedWire {
                    session_id: session_id.into(),
                },
            ),
            Self::Response(Resp::Error(v)) => encode_json(kind::RESP_ERROR, v),
            Self::LiveView(MeshLiveViewFrame::Open(v)) => encode_json(kind::LIVE_VIEW_OPEN, v),
            Self::LiveView(MeshLiveViewFrame::Opened) => {
                Ok(start_frame(kind::LIVE_VIEW_OPENED, 0)?.freeze())
            }
            Self::Datagram(MeshDatagram::Heartbeat(v)) => encode_json(kind::DGRAM_HEARTBEAT, v),
            Self::Datagram(MeshDatagram::Screencast(v)) => v.encode(),
        }
    }

    pub fn decode(mut input: Bytes) -> Result<Self, FrameError> {
        let available = input.len();
        let prefix = input.try_get_u32().map_err(|_| FrameError::Truncated {
            needed: FRAME_PREFIX_LEN,
            available,
        })?;
        let len = check_declared_len(prefix)?;
        Self::decode_body(len, input)
    }

    pub(crate) fn decode_body(len: usize, mut body: Bytes) -> Result<Self, FrameError> {
        if body.len() < len {
            return Err(FrameError::Truncated {
                needed: len,
                available: body.len(),
            });
        }
        if body.len() > len {
            return Err(FrameError::TrailingBytes(body.len() - len));
        }
        let kind = body
            .try_get_u8()
            .map_err(|_| FrameError::Malformed("empty frame"))?;
        use MeshRequest as Req;
        use MeshResponse as Resp;
        Ok(match kind {
            kind::REQ_EXEC => Self::Request(Req::ExecCommand(from_json(&body)?)),
            kind::REQ_REGISTER => Self::Request(Req::RegisterNode(from_json(&body)?)),
            kind::REQ_HEARTBEAT => Self::Request(Req::Heartbeat(from_json(&body)?)),
            kind::REQ_PUSH_DELTA => Self::Request(Req::PushProfileDelta(decode_delta(body)?)),
            kind::REQ_PULL_DELTA => Self::Request(Req::PullProfileDelta(from_json(&body)?)),
            kind::REQ_CREATE_SESSION => Self::Request(Req::CreateSession(from_json(&body)?)),
            kind::REQ_CLOSE_SESSION => Self::Request(Req::CloseSession(from_json(&body)?)),
            kind::RESP_EXEC => Self::Response(Resp::ExecCommand(from_json(&body)?)),
            kind::RESP_REGISTER => Self::Response(Resp::RegisterNode(from_json(&body)?)),
            kind::RESP_HEARTBEAT => Self::Response(Resp::Heartbeat(from_json(&body)?)),
            kind::RESP_PUSH_DELTA => Self::Response(Resp::PushProfileDelta(from_json(&body)?)),
            kind::RESP_PULL_DELTA => Self::Response(Resp::PullProfileDelta(decode_delta(body)?)),
            kind::RESP_SESSION_CREATED => {
                let wire: SessionCreatedWire<'static> = from_json(&body)?;
                Self::Response(Resp::SessionCreated {
                    session_id: wire.session_id.into_owned(),
                    ready: wire.ready,
                })
            }
            kind::RESP_SESSION_CLOSED => {
                let wire: SessionClosedWire<'static> = from_json(&body)?;
                Self::Response(Resp::SessionClosed {
                    session_id: wire.session_id.into_owned(),
                })
            }
            kind::RESP_ERROR => Self::Response(Resp::Error(from_json(&body)?)),
            kind::LIVE_VIEW_OPEN => Self::LiveView(MeshLiveViewFrame::Open(from_json(&body)?)),
            kind::LIVE_VIEW_OPENED if body.is_empty() => Self::LiveView(MeshLiveViewFrame::Opened),
            kind::LIVE_VIEW_OPENED => {
                return Err(FrameError::Malformed("unexpected live view payload"));
            }
            kind::DGRAM_HEARTBEAT => Self::Datagram(MeshDatagram::Heartbeat(from_json(&body)?)),
            kind::DGRAM_SCREENCAST => {
                Self::Datagram(MeshDatagram::Screencast(ScreencastFragment::decode(body)?))
            }
            other => return Err(FrameError::UnknownKind(other)),
        })
    }
}

pub(crate) fn check_declared_len(prefix: u32) -> Result<usize, FrameError> {
    let len = usize::try_from(prefix).map_err(|_| FrameError::Oversized(usize::MAX))?;
    match len {
        0 => Err(FrameError::Malformed("empty frame")),
        1..=MAX_MESH_FRAME_BYTES => Ok(len),
        _ => Err(FrameError::Oversized(len)),
    }
}

fn start_frame(kind: u8, payload_len: usize) -> Result<BytesMut, FrameError> {
    let len = payload_len.saturating_add(1);
    if len > MAX_MESH_FRAME_BYTES {
        return Err(FrameError::Oversized(len));
    }
    let prefix = u32::try_from(len).map_err(|_| FrameError::Oversized(len))?;
    let mut out = BytesMut::with_capacity(FRAME_PREFIX_LEN + len);
    out.put_u32(prefix);
    out.put_u8(kind);
    Ok(out)
}

fn to_json<T: Serialize>(value: &T) -> Result<Vec<u8>, FrameError> {
    serde_json::to_vec(value).map_err(|e| FrameError::Json(e.to_string()))
}

fn from_json<T: DeserializeOwned>(payload: &[u8]) -> Result<T, FrameError> {
    serde_json::from_slice(payload).map_err(|e| FrameError::Json(e.to_string()))
}

fn encode_json<T: Serialize>(kind: u8, value: &T) -> Result<Bytes, FrameError> {
    let json = to_json(value)?;
    let mut out = start_frame(kind, json.len())?;
    out.put_slice(&json);
    Ok(out.freeze())
}

fn encode_delta(kind: u8, chunk: &ProfileDeltaChunk) -> Result<Bytes, FrameError> {
    chunk.validate()?;
    let meta = to_json(&chunk.meta)?;
    let meta_len = u32::try_from(meta.len()).map_err(|_| FrameError::Oversized(meta.len()))?;
    let mut out = start_frame(kind, 4 + meta.len() + chunk.blob.len())?;
    out.put_u32(meta_len);
    out.put_slice(&meta);
    out.put_slice(&chunk.blob);
    Ok(out.freeze())
}

fn decode_delta(mut body: Bytes) -> Result<ProfileDeltaChunk, FrameError> {
    let meta_len = body
        .try_get_u32()
        .map_err(|_| FrameError::Malformed("missing delta metadata length"))?;
    let meta = take(&mut body, usize::try_from(meta_len).unwrap_or(usize::MAX))?;
    let chunk = ProfileDeltaChunk {
        meta: from_json::<ProfileDeltaMeta>(&meta)?,
        blob: body,
    };
    chunk.validate()?;
    Ok(chunk)
}

fn take(body: &mut Bytes, len: usize) -> Result<Bytes, FrameError> {
    if body.len() < len {
        return Err(FrameError::Truncated {
            needed: len,
            available: body.len(),
        });
    }
    Ok(body.split_to(len))
}

impl ScreencastFragment {
    pub(crate) fn encoded_overhead(session_id: &str) -> usize {
        FRAME_PREFIX_LEN + 1 + SCREENCAST_FIXED_LEN + session_id.len()
    }

    fn validate(&self) -> Result<(), FrameError> {
        if self.index >= self.count {
            return Err(FrameError::Malformed("fragment index out of range"));
        }
        if self.session_id.is_empty() || self.data.is_empty() {
            return Err(FrameError::Malformed("empty fragment field"));
        }
        Ok(())
    }

    fn encode(&self) -> Result<Bytes, FrameError> {
        self.validate()?;
        let sid_len = u8::try_from(self.session_id.len())
            .map_err(|_| FrameError::Malformed("session id longer than 255 bytes"))?;
        let mut out = start_frame(
            kind::DGRAM_SCREENCAST,
            SCREENCAST_FIXED_LEN + self.session_id.len() + self.data.len(),
        )?;
        out.put_u16(self.index);
        out.put_u16(self.count);
        out.put_u64(self.seq);
        out.put_u64(self.timestamp_ms);
        out.put_u8(if self.keyframe { FLAG_KEYFRAME } else { 0 });
        out.put_u8(sid_len);
        out.put_slice(self.session_id.as_bytes());
        out.put_slice(&self.data);
        Ok(out.freeze())
    }

    fn decode(mut body: Bytes) -> Result<Self, FrameError> {
        let mut head = take(&mut body, SCREENCAST_FIXED_LEN)?;
        let index = head.get_u16();
        let count = head.get_u16();
        let seq = head.get_u64();
        let timestamp_ms = head.get_u64();
        let flags = head.get_u8();
        let sid = take(&mut body, usize::from(head.get_u8()))?;
        if flags & !FLAG_KEYFRAME != 0 {
            return Err(FrameError::Malformed("unknown screencast flags"));
        }
        let fragment = Self {
            session_id: std::str::from_utf8(&sid)
                .map_err(|_| FrameError::Malformed("session id is not UTF-8"))?
                .to_owned(),
            seq,
            timestamp_ms,
            keyframe: flags & FLAG_KEYFRAME != 0,
            index,
            count,
            data: body,
        };
        fragment.validate()?;
        Ok(fragment)
    }
}
