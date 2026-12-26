use super::{Display, x11_error};
use crate::input::{KeyInput, modifiers};
use vanta_proto::{ErrorCode, VantaError};
use x11rb::NO_SYMBOL;
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    ConnectionExt as _, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, KeyButMask, Keycode, Keysym,
};

const MAX_HELD_KEYS: usize = 32;

const SHIFT_L: Keysym = 0xffe1;
const SHIFT_R: Keysym = 0xffe2;
const CONTROL_L: Keysym = 0xffe3;
const CONTROL_R: Keysym = 0xffe4;
const ALT_L: Keysym = 0xffe9;
const ALT_R: Keysym = 0xffea;
const SUPER_L: Keysym = 0xffeb;
const SUPER_R: Keysym = 0xffec;

#[derive(Default)]
pub(super) struct Keyboard {
    layout: Option<Layout>,
    held: Vec<HeldKey>,

    next_spare: usize,
}

struct HeldKey {
    code: String,
    keycode: Keycode,
    modifier: Option<u8>,
}

struct Layout {
    min_keycode: Keycode,
    per_keycode: usize,
    keysyms: Vec<Keysym>,

    spare: Vec<Keycode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Position {
    keycode: Keycode,

    shift: Option<bool>,

    letter: bool,
}

impl Keyboard {
    pub(super) fn drain_events(&mut self, display: &Display) -> Result<(), VantaError> {
        while let Some(event) = display.conn.poll_for_event().map_err(x11_error)? {
            if matches!(event, Event::MappingNotify(_)) {
                self.layout = None;
            }
        }
        Ok(())
    }

    pub(super) fn release_lost_modifiers(
        &mut self,
        display: &Display,
        reported: u8,
        check_server_mask: bool,
    ) -> Result<(), VantaError> {
        for key in self.held.extract_if(.., |key| {
            key.modifier
                .is_some_and(|modifier| reported & modifier == 0)
        }) {
            display.fake_input(KEY_RELEASE_EVENT, key.keycode, 0, 0)?;
        }
        if !check_server_mask {
            return Ok(());
        }
        let mask = display
            .conn
            .query_pointer(display.root)
            .map_err(x11_error)?
            .reply()
            .map_err(x11_error)?
            .mask;
        let checks: [(KeyButMask, u8, [Keysym; 2]); 4] = [
            (KeyButMask::CONTROL, modifiers::CTRL, [CONTROL_L, CONTROL_R]),
            (KeyButMask::MOD1, modifiers::ALT, [ALT_L, ALT_R]),
            (KeyButMask::MOD4, modifiers::META, [SUPER_L, SUPER_R]),
            (KeyButMask::SHIFT, modifiers::SHIFT, [SHIFT_L, SHIFT_R]),
        ];
        for (x_bit, mod_bit, syms) in checks {
            if mask.contains(x_bit) && (reported & mod_bit == 0) {
                for sym in syms {
                    if let Ok(pos) = self.locate(display, sym) {
                        let _ = display.fake_input(KEY_RELEASE_EVENT, pos.keycode, 0, 0);
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn press(&mut self, display: &Display, key: &KeyInput) -> Result<(), VantaError> {
        let id = key_id(key);

        if self.held.iter().any(|held| held.code == id) {
            return Ok(());
        }

        let Some(keysym) = keysym_for(&key.key, &key.code) else {
            return Ok(());
        };
        if self.held.len() >= MAX_HELD_KEYS {
            return Err(VantaError::new(
                ErrorCode::LimitExceeded,
                "too many keys held down",
            ));
        }
        let position = self.locate(display, keysym)?;
        let shift_fix = match position.shift {
            Some(wanted) => self.shift_fix(display, position.letter, wanted)?,
            None => Vec::new(),
        };
        for &(kind, keycode) in &shift_fix {
            display.fake_input(kind, keycode, 0, 0)?;
        }
        display.fake_input(KEY_PRESS_EVENT, position.keycode, 0, 0)?;
        for &(kind, keycode) in shift_fix.iter().rev() {
            let undo = if kind == KEY_PRESS_EVENT {
                KEY_RELEASE_EVENT
            } else {
                KEY_PRESS_EVENT
            };
            display.fake_input(undo, keycode, 0, 0)?;
        }
        self.held.push(HeldKey {
            code: id.to_owned(),
            keycode: position.keycode,
            modifier: modifier_bit(&key.key),
        });
        Ok(())
    }

    pub(super) fn release(&mut self, display: &Display, key: &KeyInput) -> Result<(), VantaError> {
        let id = key_id(key);
        if let Some(index) = self.held.iter().position(|held| held.code == id) {
            let held = self.held.swap_remove(index);
            display.fake_input(KEY_RELEASE_EVENT, held.keycode, 0, 0)?;
        }
        Ok(())
    }

    pub(super) fn release_all(&mut self, display: &Display) -> Result<(), VantaError> {
        for held in std::mem::take(&mut self.held) {
            display.fake_input(KEY_RELEASE_EVENT, held.keycode, 0, 0)?;
        }
        self.release_lost_modifiers(display, 0, true)?;
        Ok(())
    }

    fn shift_fix(
        &mut self,
        display: &Display,
        letter: bool,
        wanted: bool,
    ) -> Result<Vec<(u8, Keycode)>, VantaError> {
        let state = display
            .conn
            .query_pointer(display.root)
            .map_err(x11_error)?
            .reply()
            .map_err(x11_error)?
            .mask;
        let shift = state.contains(KeyButMask::SHIFT);
        let caps = letter && state.contains(KeyButMask::LOCK);
        if shift ^ caps == wanted {
            return Ok(Vec::new());
        }
        if shift {
            let held = self.held.iter();
            return Ok(held
                .filter(|key| key.modifier == Some(modifiers::SHIFT))
                .map(|key| (KEY_RELEASE_EVENT, key.keycode))
                .collect());
        }
        let shift_key = self.locate(display, SHIFT_L)?.keycode;
        Ok(vec![(KEY_PRESS_EVENT, shift_key)])
    }

    fn locate(&mut self, display: &Display, keysym: Keysym) -> Result<Position, VantaError> {
        let layout = match &mut self.layout {
            Some(layout) => layout,
            empty => empty.insert(Layout::read(display)?),
        };
        if let Some(position) = layout.find(keysym) {
            return Ok(position);
        }
        let held = &self.held;
        let count = layout.spare.len();
        let keycode = (0..count)
            .map(|offset| layout.spare[(self.next_spare + offset) % count])
            .find(|keycode| held.iter().all(|key| key.keycode != *keycode))
            .ok_or_else(|| {
                VantaError::new(
                    ErrorCode::LimitExceeded,
                    "no free keycode for a character outside the keyboard layout",
                )
            })?;
        self.next_spare = self.next_spare.wrapping_add(1);
        display
            .conn
            .change_keyboard_mapping(1, keycode, 2, &[keysym, keysym])
            .map_err(x11_error)?
            .check()
            .map_err(x11_error)?;
        layout.bind(keycode, keysym);
        Ok(Position {
            keycode,
            shift: None,
            letter: false,
        })
    }
}

impl Layout {
    fn read(display: &Display) -> Result<Self, VantaError> {
        let setup = display.conn.setup();
        let min_keycode = setup.min_keycode;
        let count = setup.max_keycode - min_keycode + 1;
        let reply = display
            .conn
            .get_keyboard_mapping(min_keycode, count)
            .map_err(x11_error)?
            .reply()
            .map_err(x11_error)?;
        Ok(Self::new(
            min_keycode,
            usize::from(reply.keysyms_per_keycode),
            reply.keysyms,
        ))
    }

    fn new(min_keycode: Keycode, per_keycode: usize, keysyms: Vec<Keysym>) -> Self {
        let per_keycode = per_keycode.max(1);
        let spare = (min_keycode..=Keycode::MAX)
            .zip(keysyms.chunks_exact(per_keycode))
            .filter(|(_, symbols)| symbols.iter().all(|symbol| *symbol == NO_SYMBOL))
            .map(|(keycode, _)| keycode)
            .collect();
        Self {
            min_keycode,
            per_keycode,
            keysyms,
            spare,
        }
    }

    fn find(&self, keysym: Keysym) -> Option<Position> {
        let symbols = |level: usize| {
            (self.min_keycode..=Keycode::MAX)
                .zip(self.keysyms.chunks_exact(self.per_keycode))
                .find(move |(_, symbols)| symbols.get(level) == Some(&keysym))
        };

        let (shifted, (keycode, symbols)) = symbols(0)
            .map(|found| (false, found))
            .or_else(|| symbols(1).map(|found| (true, found)))?;
        let plain = symbols[0];
        let upper = symbols.get(1).copied().unwrap_or(NO_SYMBOL);
        Some(Position {
            keycode,
            shift: (upper != NO_SYMBOL && upper != plain && character(keysym).is_some())
                .then_some(shifted),
            letter: match (character(plain), character(upper)) {
                (Some(plain), Some(upper)) => plain != upper && plain.to_uppercase().eq([upper]),
                _ => false,
            },
        })
    }

    fn bind(&mut self, keycode: Keycode, keysym: Keysym) {
        let start = usize::from(keycode - self.min_keycode) * self.per_keycode;
        for symbol in self.keysyms.iter_mut().skip(start).take(self.per_keycode) {
            *symbol = keysym;
        }
    }
}

fn key_id(key: &KeyInput) -> &str {
    if key.code.is_empty() {
        &key.key
    } else {
        &key.code
    }
}

fn modifier_bit(key: &str) -> Option<u8> {
    match key {
        "Shift" => Some(modifiers::SHIFT),
        "Control" => Some(modifiers::CTRL),
        "Alt" => Some(modifiers::ALT),
        "Meta" => Some(modifiers::META),
        _ => None,
    }
}

fn character(keysym: Keysym) -> Option<char> {
    match keysym {
        0x20..=0x7e | 0xa0..=0xff => char::from_u32(keysym),
        0x0100_0100..=0x0110_ffff => char::from_u32(keysym & 0x00ff_ffff),
        _ => None,
    }
}

fn keysym_for(key: &str, code: &str) -> Option<Keysym> {
    let mut characters = key.chars();
    if let (Some(character), None) = (characters.next(), characters.next()) {
        if let Some(digit) = code.strip_prefix("Numpad") {
            match (digit, character) {
                (_, '0'..='9') => return Some(0xffb0 + (character as u32 - '0' as u32)),
                ("Multiply", _) => return Some(0xffaa),
                ("Add", _) => return Some(0xffab),
                ("Subtract", _) => return Some(0xffad),
                ("Divide", _) => return Some(0xffaf),
                _ => {}
            }
        }
        return match character as u32 {
            point @ (0x20..=0x7e | 0xa0..=0xff) => Some(point),
            point @ 0x100.. => Some(0x0100_0000 | point),
            _ => None,
        };
    }
    let right = code.ends_with("Right");
    Some(match key {
        "Backspace" => 0xff08,
        "Tab" => 0xff09,
        "Enter" if code == "NumpadEnter" => 0xff8d,
        "Enter" => 0xff0d,
        "Pause" => 0xff13,
        "ScrollLock" => 0xff14,
        "Escape" => 0xff1b,
        "Home" => 0xff50,
        "ArrowLeft" => 0xff51,
        "ArrowUp" => 0xff52,
        "ArrowRight" => 0xff53,
        "ArrowDown" => 0xff54,
        "PageUp" => 0xff55,
        "PageDown" => 0xff56,
        "End" => 0xff57,
        "PrintScreen" => 0xff61,
        "Insert" => 0xff63,
        "ContextMenu" => 0xff67,
        "NumLock" => 0xff7f,
        "Shift" if right => 0xffe2,
        "Shift" => SHIFT_L,
        "Control" if right => 0xffe4,
        "Control" => 0xffe3,
        "CapsLock" => 0xffe5,
        "Alt" if right => 0xffea,
        "Alt" => 0xffe9,
        "Meta" if right => 0xffec,
        "Meta" => 0xffeb,
        "AltGraph" => 0xfe03,
        "Delete" => 0xffff,
        _ => {
            let number: u32 = key.strip_prefix('F')?.parse().ok()?;
            (1..=24).contains(&number).then_some(0xffbd + number)?
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_dom_keys_to_keysyms() {
        for (key, code, keysym) in [
            ("a", "KeyA", Some(0x61)),
            ("é", "Digit2", Some(0xe9)),
            ("€", "KeyE", Some(0x0100_20ac)),
            ("5", "Numpad5", Some(0xffb5)),
            ("Enter", "NumpadEnter", Some(0xff8d)),
            ("Shift", "ShiftRight", Some(0xffe2)),
            ("F1", "F1", Some(0xffbe)),
            ("F12", "F12", Some(0xffc9)),
            ("F99", "F99", None),
            ("Dead", "BracketLeft", None),
            ("\u{7}", "", None),
        ] {
            assert_eq!(keysym_for(key, code), keysym, "{key}");
        }
    }

    #[test]
    fn finds_the_shift_level_of_a_symbol() {
        let mut layout = Layout::new(8, 2, vec![0x61, 0x41, 0x37, 0x26, 0xff0d, 0, 0, 0]);
        let found = |keycode, shift, letter| {
            Some(Position {
                keycode,
                shift,
                letter,
            })
        };
        assert_eq!(layout.find(0x61), found(8, Some(false), true));
        assert_eq!(layout.find(0x41), found(8, Some(true), true));
        assert_eq!(layout.find(0x26), found(9, Some(true), false));
        assert_eq!(layout.find(0xff0d), found(10, None, false));
        assert_eq!(layout.spare, [11]);
        assert_eq!(layout.find(0xe9), None);
        layout.bind(11, 0xe9);
        assert_eq!(layout.find(0xe9), found(11, None, false));
    }
}
