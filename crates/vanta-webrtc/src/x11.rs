mod capture;
mod keyboard;
mod pointer;

pub use capture::X11Capture;

use crate::capture::{CaptureBackend, CapturedFrame};
use crate::input::{InputBackend, KeyAction, MouseAction, ViewerInputEvent};
use keyboard::Keyboard;
use pointer::Pointer;
use vanta_proto::{ErrorCode, VantaError};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::Window;
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

pub struct X11Backend {
    pub capture: X11Capture,
    pub input: X11Input,
}

impl X11Backend {
    pub fn connect(display: Option<&str>) -> Result<Self, VantaError> {
        Ok(Self {
            capture: X11Capture::connect(display)?,
            input: X11Input::connect(display)?,
        })
    }

    pub fn into_parts(self) -> (X11Capture, X11Input) {
        (self.capture, self.input)
    }
}

impl CaptureBackend for X11Backend {
    fn poll_dirty_frame(&mut self) -> Result<Option<CapturedFrame>, VantaError> {
        self.capture.poll_dirty_frame()
    }

    fn resume(&mut self) -> Result<(), VantaError> {
        self.capture.resume()
    }

    fn suspend(&mut self) {
        self.capture.suspend();
    }

    fn refresh(&mut self) {
        self.capture.refresh();
    }
}

impl InputBackend for X11Backend {
    fn apply_input(&mut self, ev: ViewerInputEvent) -> Result<(), VantaError> {
        self.input.apply_input(ev)
    }

    fn release_all(&mut self) -> Result<(), VantaError> {
        self.input.release_all()
    }
}

pub struct X11Input {
    display: Display,
    keyboard: Keyboard,
    pointer: Pointer,
}

impl X11Input {
    pub fn connect(display: Option<&str>) -> Result<Self, VantaError> {
        let display = Display::connect(display)?;
        display
            .conn
            .xtest_get_version(2, 2)
            .map_err(x11_error)?
            .reply()
            .map_err(x11_error)?;
        let mut keyboard = Keyboard::default();

        let _ = keyboard.release_lost_modifiers(&display, 0, true);
        let _ = display.conn.flush();
        Ok(Self {
            display,
            keyboard,
            pointer: Pointer::default(),
        })
    }

    fn apply(&mut self, ev: ViewerInputEvent) -> Result<(), VantaError> {
        self.keyboard.drain_events(&self.display)?;

        let is_passive_move = matches!(
            ev,
            ViewerInputEvent::Mouse(ref m) if m.event == MouseAction::Move
        );
        self.keyboard
            .release_lost_modifiers(&self.display, ev.modifiers(), !is_passive_move)?;
        match ev {
            ViewerInputEvent::Mouse(mouse) => {
                self.pointer.move_to(&self.display, mouse.x, mouse.y)?;
                match mouse.event {
                    MouseAction::Move => Ok(()),
                    MouseAction::Down => self.pointer.press(&self.display, mouse.button),
                    MouseAction::Up => self.pointer.release(&self.display, mouse.button),
                    MouseAction::Wheel => self.pointer.scroll(&self.display, mouse.dx, mouse.dy),
                }
            }
            ViewerInputEvent::Key(key) => match key.event {
                KeyAction::Down => self.keyboard.press(&self.display, &key),
                KeyAction::Up => self.keyboard.release(&self.display, &key),
            },
        }
    }
}

impl InputBackend for X11Input {
    fn apply_input(&mut self, ev: ViewerInputEvent) -> Result<(), VantaError> {
        let applied = self.apply(ev);
        self.display.conn.flush().map_err(x11_error)?;
        applied
    }

    fn release_all(&mut self) -> Result<(), VantaError> {
        self.keyboard.release_all(&self.display)?;
        self.pointer.release_all(&self.display)?;
        self.display.conn.flush().map_err(x11_error)
    }
}

impl Drop for X11Input {
    fn drop(&mut self) {
        let _ = self.release_all();
    }
}

struct Display {
    conn: RustConnection,
    root: Window,
}

impl Display {
    fn connect(name: Option<&str>) -> Result<Self, VantaError> {
        let (conn, screen) = x11rb::connect(name).map_err(|error| {
            VantaError::with_detail(
                ErrorCode::NotReady,
                "cannot connect to the X display",
                error.to_string(),
            )
        })?;
        let root = conn
            .setup()
            .roots
            .get(screen)
            .ok_or_else(|| VantaError::new(ErrorCode::NotReady, "the X display has no screen"))?
            .root;
        Ok(Self { conn, root })
    }

    fn fake_input(&self, kind: u8, detail: u8, x: i16, y: i16) -> Result<(), VantaError> {
        self.conn
            .xtest_fake_input(kind, detail, 0, self.root, x, y, 0)
            .map(|cookie| cookie.ignore_error())
            .map_err(x11_error)
    }
}

fn x11_error(error: impl std::fmt::Display) -> VantaError {
    VantaError::with_detail(ErrorCode::Internal, "X11 request failed", error.to_string())
}
