use bytes::BytesMut;
use serde::Deserialize;
use std::borrow::Cow;
use std::fmt::Write;
use vanta_proto::{ErrorCode, VantaError};

#[derive(Deserialize)]
#[serde(transparent)]
pub(crate) struct Text<'a>(#[serde(borrow)] pub(crate) Cow<'a, str>);

pub(crate) fn decode<'a, T: Deserialize<'a>>(what: &str, frame: &'a [u8]) -> Result<T, VantaError> {
    serde_json::from_slice(frame).map_err(|e| malformed(what, &e.to_string()))
}

pub(crate) fn malformed(what: &str, detail: &str) -> VantaError {
    VantaError::with_detail(
        ErrorCode::InvalidArgument,
        format!("malformed {what}"),
        detail,
    )
}

pub(crate) fn put(buf: &mut BytesMut, text: &str) {
    buf.extend_from_slice(text.as_bytes());
}

pub(crate) fn put_int(buf: &mut BytesMut, value: impl std::fmt::Display) {
    let _ = write!(buf, "{value}");
}

pub(crate) fn put_str(buf: &mut BytesMut, text: &str) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    buf.extend_from_slice(b"\"");
    let bytes = text.as_bytes();
    let mut copied = 0;
    for (i, &byte) in bytes.iter().enumerate() {
        if byte >= 0x20 && byte != b'"' && byte != b'\\' {
            continue;
        }
        buf.extend_from_slice(&bytes[copied..i]);
        copied = i + 1;
        if byte < 0x20 {
            let (high, low) = (HEX[usize::from(byte >> 4)], HEX[usize::from(byte & 15)]);
            buf.extend_from_slice(&[b'\\', b'u', b'0', b'0', high, low]);
        } else {
            buf.extend_from_slice(&[b'\\', byte]);
        }
    }
    buf.extend_from_slice(&bytes[copied..]);
    buf.extend_from_slice(b"\"");
}
