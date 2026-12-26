use crate::frame::{FRAME_PREFIX_LEN, FrameError, MeshFrame, check_declared_len};
use crate::protocol::MeshDatagram;
use bytes::{Bytes, BytesMut};
use quinn::{
    Connection, ConnectionError, IdleTimeout, ReadExactError, RecvStream, SendDatagramError,
    TransportConfig, VarInt,
};
use std::time::Duration;
use vanta_proto::{ErrorCode, VantaError};

pub(crate) const CLOSE_NORMAL: VarInt = VarInt::from_u32(0);

const CRYPTO_ERRORS: std::ops::RangeInclusive<u64> = 0x0100..=0x01ff;

pub(crate) fn transport_config(
    idle_timeout: Duration,
    max_streams: u32,
    keep_alive: Option<Duration>,
) -> Result<TransportConfig, VantaError> {
    let idle = IdleTimeout::try_from(idle_timeout).map_err(|e| {
        VantaError::with_detail(
            ErrorCode::InvalidArgument,
            "invalid idle timeout",
            e.to_string(),
        )
    })?;
    let mut config = TransportConfig::default();
    config
        .max_idle_timeout(Some(idle))
        .keep_alive_interval(keep_alive)
        .max_concurrent_bidi_streams(VarInt::from_u32(max_streams))
        .max_concurrent_uni_streams(VarInt::from_u32(0));
    Ok(config)
}

pub(crate) fn transport_failed(message: &str, error: impl ToString) -> VantaError {
    VantaError::with_detail(ErrorCode::TransportFailed, message, error.to_string())
}

pub(crate) fn connection_error(error: ConnectionError) -> VantaError {
    let transport_code = match &error {
        ConnectionError::TransportError(e) => Some(u64::from(e.code)),
        ConnectionError::ConnectionClosed(close) => Some(u64::from(close.error_code)),
        _ => None,
    };
    let (code, message) = match (&error, transport_code) {
        (_, Some(c)) if CRYPTO_ERRORS.contains(&c) => {
            (ErrorCode::AuthFailed, "mesh TLS handshake rejected")
        }
        (ConnectionError::TimedOut, _) => (ErrorCode::Timeout, "mesh connection timed out"),
        _ => (ErrorCode::TransportFailed, "mesh connection failed"),
    };
    VantaError::with_detail(code, message, error.to_string())
}

pub(crate) async fn read_frame(recv: &mut RecvStream) -> Result<MeshFrame, VantaError> {
    let mut prefix = [0u8; FRAME_PREFIX_LEN];
    recv.read_exact(&mut prefix).await.map_err(|e| match e {
        ReadExactError::FinishedEarly(available) => FrameError::Truncated {
            needed: FRAME_PREFIX_LEN,
            available,
        }
        .into(),
        ReadExactError::ReadError(e) => read_error(e),
    })?;
    let len = check_declared_len(u32::from_be_bytes(prefix))?;

    let mut body = BytesMut::new();
    while body.len() < len {
        let chunk = recv
            .read_chunk(len - body.len(), true)
            .await
            .map_err(read_error)?
            .ok_or(FrameError::Truncated {
                needed: len,
                available: body.len(),
            })?;
        body.extend_from_slice(&chunk.bytes);
    }
    let frame = MeshFrame::decode_body(len, body.freeze())?;
    if !matches!(frame, MeshFrame::LiveView(_))
        && recv
            .read_chunk(1, true)
            .await
            .map_err(read_error)?
            .is_some()
    {
        return Err(FrameError::Malformed("stream longer than its frame").into());
    }
    Ok(frame)
}

fn read_error(error: quinn::ReadError) -> VantaError {
    match error {
        quinn::ReadError::ConnectionLost(e) => connection_error(e),
        other => transport_failed("mesh stream read failed", other),
    }
}

pub(crate) fn send_datagram(conn: &Connection, datagram: MeshDatagram) -> Result<(), VantaError> {
    let encoded = MeshFrame::Datagram(datagram).encode()?;
    conn.send_datagram(encoded).map_err(|e| match e {
        SendDatagramError::TooLarge => VantaError::new(
            ErrorCode::LimitExceeded,
            "datagram exceeds the path's maximum size",
        ),
        SendDatagramError::ConnectionLost(e) => connection_error(e),
        other => transport_failed("cannot send datagram", other),
    })
}

pub(crate) fn decode_datagram(bytes: Bytes) -> Result<MeshDatagram, VantaError> {
    match MeshFrame::decode(bytes)? {
        MeshFrame::Datagram(datagram) => Ok(datagram),
        _ => Err(FrameError::Malformed("stream frame sent as a datagram").into()),
    }
}
