use super::args::invalid;
use super::page::Page;
use crate::display::DisplaySession;
use serde_json::{Value, json};
use std::sync::Arc;
use vanta_proto::{ErrorCode, VantaError};
use vanta_webrtc::{KeyAction, KeyInput, MouseAction, MouseButton, MouseInput, ViewerInputEvent};

const VIEWPORT: &str = "(()=>{const border=(outerWidth-innerWidth)/2;\
    return[screenX+border,screenY+outerHeight-innerHeight-border,devicePixelRatio]})()";

pub(super) struct NativeInput {
    display: Arc<DisplaySession>,
    origin: (f64, f64),
    scale: f64,
}

impl NativeInput {
    pub(super) fn release(&self) {
        self.display.release_agent_input();
    }

    pub(super) fn mouse(
        &self,
        kind: &str,
        (x, y): (f64, f64),
        extra: &Value,
        modifiers: u32,
    ) -> Result<(), VantaError> {
        let event = match kind {
            "mousePressed" => MouseAction::Down,
            "mouseReleased" => MouseAction::Up,
            "mouseWheel" => MouseAction::Wheel,
            _ => MouseAction::Move,
        };
        let button = match extra["button"].as_str() {
            None | Some("left") => MouseButton::Left,
            Some("middle") => MouseButton::Middle,
            Some("right") => MouseButton::Right,
            Some(other) => return Err(invalid(format!("unknown mouse button '{other}'"))),
        };
        let clicks = extra["clickCount"].as_u64();
        self.display.inject(ViewerInputEvent::Mouse(MouseInput {
            event,
            x: ((self.origin.0 + x) * self.scale).round() as i32,
            y: ((self.origin.1 + y) * self.scale).round() as i32,
            button,
            clicks: clicks.and_then(|n| n.try_into().ok()).unwrap_or(0),
            modifiers: modifier_bits(modifiers),
            dx: extra["deltaX"].as_f64().unwrap_or(0.0),
            dy: extra["deltaY"].as_f64().unwrap_or(0.0),
        }))
    }

    pub(super) fn key(
        &self,
        key: &str,
        code: &str,
        down: bool,
        modifiers: u32,
    ) -> Result<(), VantaError> {
        self.display.inject(ViewerInputEvent::Key(KeyInput {
            event: if down { KeyAction::Down } else { KeyAction::Up },
            key: key.to_owned(),
            code: code.to_owned(),
            text: String::new(),
            modifiers: modifier_bits(modifiers),
        }))
    }
}

fn modifier_bits(modifiers: u32) -> u8 {
    (modifiers & 0xf) as u8
}

impl<'a> Page<'a> {
    pub(super) async fn with_native_input(&self) -> Result<Page<'a>, VantaError> {
        let mut page = Page::new(self.session, self.timeout_ms);
        page.acts = self.acts;

        if let Some(display) = self.session.display()
            && !self.session.is_viewport_emulated()
        {
            let (x, y, scale) = self.viewport_on_screen().await?;
            page.native = Some(NativeInput {
                display,
                origin: (x, y),
                scale,
            });
        }
        Ok(page)
    }

    async fn viewport_on_screen(&self) -> Result<(f64, f64, f64), VantaError> {
        let tree = self.call("Page.getFrameTree", json!({})).await?;
        let world = self
            .call(
                "Page.createIsolatedWorld",
                json!({
                    "frameId": tree["frameTree"]["frame"]["id"],
                    "worldName": "vanta",
                }),
            )
            .await?;
        let result = self
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": VIEWPORT,
                    "contextId": world["executionContextId"],
                    "returnByValue": true,
                }),
            )
            .await?;
        let value = &result["result"]["value"];
        match (value[0].as_f64(), value[1].as_f64(), value[2].as_f64()) {
            (Some(x), Some(y), Some(scale)) => Ok((x, y, scale)),
            _ => Err(VantaError::new(
                ErrorCode::Internal,
                "the browser did not say where its window is",
            )),
        }
    }
}
