use bytes::{BufMut, Bytes, BytesMut};
use serde_json::Value;
use vanta_webrtc::{
    EncodedVideoPacket, KeyAction, KeyInput, MouseAction, MouseButton, MouseInput, ViewerInputEvent,
};

const HBV1_MAGIC: &[u8; 4] = b"HBV1";
const HBV1_HEADER_LEN: usize = 16;

pub(crate) fn pack_h264_frame(packet: &EncodedVideoPacket, timestamp_ms: u32) -> Bytes {
    let mut buf = BytesMut::with_capacity(HBV1_HEADER_LEN + packet.data.len());
    buf.put_slice(HBV1_MAGIC);
    buf.put_u8(u8::from(packet.keyframe));
    buf.put_slice(&[0u8; 3]);
    buf.put_u16_le(u16::try_from(packet.width).unwrap_or(u16::MAX));
    buf.put_u16_le(u16::try_from(packet.height).unwrap_or(u16::MAX));
    buf.put_u32_le(timestamp_ms);
    buf.put_slice(&packet.data);
    buf.freeze()
}

pub(crate) fn parse_cdp_input_for_x11(method: &str, params_json: &str) -> Option<ViewerInputEvent> {
    let params: Value = serde_json::from_str(params_json).ok()?;
    let modifiers = params
        .get("modifiers")
        .and_then(Value::as_u64)
        .and_then(|m| u8::try_from(m).ok())
        .unwrap_or(0);

    match method {
        "Input.dispatchMouseEvent" => {
            let event = match params.get("type").and_then(Value::as_str)? {
                "mouseMoved" => MouseAction::Move,
                "mousePressed" => MouseAction::Down,
                "mouseReleased" => MouseAction::Up,
                "mouseWheel" => MouseAction::Wheel,
                _ => return None,
            };
            let x = params.get("x").and_then(Value::as_f64)?.round() as i32;
            let y = params.get("y").and_then(Value::as_f64)?.round() as i32;
            let button = match params.get("button").and_then(Value::as_str) {
                Some("right") => MouseButton::Right,
                Some("middle") => MouseButton::Middle,
                _ => MouseButton::Left,
            };
            let clicks = params
                .get("clickCount")
                .and_then(Value::as_u64)
                .and_then(|c| u32::try_from(c).ok())
                .unwrap_or(1);
            let dx = params.get("deltaX").and_then(Value::as_f64).unwrap_or(0.0);
            let dy = params.get("deltaY").and_then(Value::as_f64).unwrap_or(0.0);
            Some(ViewerInputEvent::Mouse(MouseInput {
                event,
                x,
                y,
                button,
                clicks,
                modifiers,
                dx,
                dy,
            }))
        }
        "Input.dispatchKeyEvent" => {
            let event = match params.get("type").and_then(Value::as_str)? {
                "keyDown" | "rawKeyDown" => KeyAction::Down,
                "keyUp" => KeyAction::Up,
                _ => return None,
            };
            let key = params
                .get("key")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let code = params
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let text = params
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            Some(ViewerInputEvent::Key(KeyInput {
                event,
                key,
                code,
                text,
                modifiers,
            }))
        }
        _ => None,
    }
}
