use serde::Deserialize;
use vanta_policy::ViewerInput;
use vanta_proto::{ErrorCode, VantaError};

pub mod modifiers {
    pub const ALT: u8 = 1;
    pub const CTRL: u8 = 2;
    pub const META: u8 = 4;
    pub const SHIFT: u8 = 8;
}

const MAX_MESSAGE_BYTES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type")]
pub enum ViewerChannelMessage {
    #[serde(rename = "mouse")]
    Mouse(MouseInput),
    #[serde(rename = "key")]
    Key(KeyInput),
    #[serde(rename = "release_control")]
    ReleaseControl,
}

impl ViewerChannelMessage {
    pub fn parse(message: &[u8]) -> Result<Self, VantaError> {
        if message.len() > MAX_MESSAGE_BYTES {
            return Err(VantaError::new(
                ErrorCode::LimitExceeded,
                "viewer input message is too large",
            ));
        }
        serde_json::from_slice(message).map_err(|error| {
            VantaError::with_detail(
                ErrorCode::InvalidArgument,
                "malformed viewer input message",
                error.to_string(),
            )
        })
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ViewerInputEvent {
    Mouse(MouseInput),
    Key(KeyInput),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MouseAction {
    Down,
    Up,
    Move,
    Wheel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MouseButton {
    #[default]
    Left,
    Middle,
    Right,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct MouseInput {
    pub event: MouseAction,
    pub x: i32,
    pub y: i32,
    #[serde(default)]
    pub button: MouseButton,
    #[serde(default)]
    pub clicks: u32,
    #[serde(default)]
    pub modifiers: u8,
    #[serde(default)]
    pub dx: f64,
    #[serde(default)]
    pub dy: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KeyAction {
    Down,
    Up,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct KeyInput {
    pub event: KeyAction,
    pub key: String,
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub modifiers: u8,
}

impl ViewerInputEvent {
    pub fn parse(message: &[u8]) -> Result<Self, VantaError> {
        if message.len() > MAX_MESSAGE_BYTES {
            return Err(VantaError::new(
                ErrorCode::LimitExceeded,
                "viewer input message is too large",
            ));
        }
        serde_json::from_slice(message).map_err(|error| {
            VantaError::with_detail(
                ErrorCode::InvalidArgument,
                "malformed viewer input message",
                error.to_string(),
            )
        })
    }

    pub fn kind(&self) -> ViewerInput {
        match self {
            Self::Mouse(mouse) if mouse.event == MouseAction::Wheel => ViewerInput::Wheel,
            Self::Mouse(_) => ViewerInput::Mouse,
            Self::Key(_) => ViewerInput::Keyboard,
        }
    }

    pub fn modifiers(&self) -> u8 {
        match self {
            Self::Mouse(mouse) => mouse.modifiers,
            Self::Key(key) => key.modifiers,
        }
    }

    pub fn is_active_takeover(&self) -> bool {
        !matches!(
            self,
            Self::Mouse(MouseInput {
                event: MouseAction::Move,
                ..
            })
        )
    }
}

pub trait InputBackend: Send {
    fn apply_input(&mut self, ev: ViewerInputEvent) -> Result<(), VantaError>;

    fn release_all(&mut self) -> Result<(), VantaError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_what_the_viewer_page_sends() {
        let down = br#"{"type":"mouse","event":"down","x":10,"y":20,"button":"right","clicks":2,"modifiers":8}"#;
        assert_eq!(
            ViewerInputEvent::parse(down),
            Ok(ViewerInputEvent::Mouse(MouseInput {
                event: MouseAction::Down,
                x: 10,
                y: 20,
                button: MouseButton::Right,
                clicks: 2,
                modifiers: modifiers::SHIFT,
                dx: 0.0,
                dy: 0.0,
            }))
        );
        let wheel =
            br#"{"type":"mouse","event":"wheel","x":1,"y":2,"dx":0,"dy":-53.5,"modifiers":0}"#;
        let wheel = ViewerInputEvent::parse(wheel).unwrap();
        assert_eq!(wheel.kind(), ViewerInput::Wheel);
        let key = br#"{"type":"key","event":"up","key":"a","code":"KeyA","modifiers":0}"#;
        let key = ViewerInputEvent::parse(key).unwrap();
        assert_eq!(key.kind(), ViewerInput::Keyboard);
    }

    #[test]
    fn rejects_malformed_and_oversized_messages() {
        for bad in [
            &b"not json"[..],
            br#"{"type":"exec","cmd":"id"}"#,
            br#"{"type":"mouse","event":"down"}"#,
            br#"{"type":"mouse","event":"move","x":99999999999,"y":0}"#,
        ] {
            let error = ViewerInputEvent::parse(bad).unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidArgument);
        }
        let error = ViewerInputEvent::parse(&vec![b' '; MAX_MESSAGE_BYTES + 1]).unwrap_err();
        assert_eq!(error.code, ErrorCode::LimitExceeded);
    }
}
