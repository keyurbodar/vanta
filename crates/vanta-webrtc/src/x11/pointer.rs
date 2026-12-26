use super::Display;
use crate::input::MouseButton;
use vanta_proto::VantaError;
use x11rb::protocol::xproto::{BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, MOTION_NOTIFY_EVENT};

const PIXELS_PER_CLICK: f64 = 100.0;

const MAX_CLICKS: f64 = 20.0;

const WHEEL_UP: u8 = 4;
const WHEEL_DOWN: u8 = 5;
const WHEEL_LEFT: u8 = 6;
const WHEEL_RIGHT: u8 = 7;

#[derive(Default)]
pub(super) struct Pointer {
    held: Vec<u8>,

    pending: (f64, f64),
}

impl Pointer {
    pub(super) fn move_to(&self, display: &Display, x: i32, y: i32) -> Result<(), VantaError> {
        let clamp = |value: i32| value.clamp(0, i32::from(i16::MAX)) as i16;
        display.fake_input(MOTION_NOTIFY_EVENT, 0, clamp(x), clamp(y))
    }

    pub(super) fn press(
        &mut self,
        display: &Display,
        button: MouseButton,
    ) -> Result<(), VantaError> {
        let button = button_code(button);
        if !self.held.contains(&button) {
            display.fake_input(BUTTON_PRESS_EVENT, button, 0, 0)?;
            self.held.push(button);
        }
        Ok(())
    }

    pub(super) fn release(
        &mut self,
        display: &Display,
        button: MouseButton,
    ) -> Result<(), VantaError> {
        let button = button_code(button);
        if self.held.contains(&button) {
            self.held.retain(|held| *held != button);
            display.fake_input(BUTTON_RELEASE_EVENT, button, 0, 0)?;
        }
        Ok(())
    }

    pub(super) fn release_all(&mut self, display: &Display) -> Result<(), VantaError> {
        self.pending = (0.0, 0.0);
        for button in std::mem::take(&mut self.held) {
            display.fake_input(BUTTON_RELEASE_EVENT, button, 0, 0)?;
        }
        Ok(())
    }

    pub(super) fn scroll(&mut self, display: &Display, dx: f64, dy: f64) -> Result<(), VantaError> {
        let horizontal = take_clicks(&mut self.pending.0, dx);
        let vertical = take_clicks(&mut self.pending.1, dy);
        for (clicks, back, forward) in [
            (horizontal, WHEEL_LEFT, WHEEL_RIGHT),
            (vertical, WHEEL_UP, WHEEL_DOWN),
        ] {
            let button = if clicks < 0 { back } else { forward };
            for _ in 0..clicks.unsigned_abs() {
                display.fake_input(BUTTON_PRESS_EVENT, button, 0, 0)?;
                display.fake_input(BUTTON_RELEASE_EVENT, button, 0, 0)?;
            }
        }
        Ok(())
    }
}

fn take_clicks(pending: &mut f64, delta: f64) -> i32 {
    if *pending * delta < 0.0 {
        *pending = 0.0;
    }
    let total = (*pending + delta / PIXELS_PER_CLICK).clamp(-MAX_CLICKS, MAX_CLICKS);
    let clicks = total.trunc();
    *pending = total - clicks;
    clicks as i32
}

fn button_code(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 1,
        MouseButton::Middle => 2,
        MouseButton::Right => 3,
    }
}

#[cfg(test)]
mod tests {
    use super::take_clicks;

    #[test]
    fn wheel_travel_accumulates_reverses_and_is_bounded() {
        let mut pending = 0.0;
        assert_eq!(take_clicks(&mut pending, 60.0), 0);
        assert_eq!(take_clicks(&mut pending, 60.0), 1);
        assert_eq!(take_clicks(&mut pending, -100.0), -1);
        assert_eq!(take_clicks(&mut pending, 1e300), 20);
        assert_eq!(pending, 0.0);
    }
}
