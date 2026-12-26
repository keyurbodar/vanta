use serde_json::{Value, json};
use vanta_proto::{ErrorCode, VantaError};

pub(super) const ALT: u32 = 1;
pub(super) const CTRL: u32 = 2;
pub(super) const META: u32 = 4;
pub(super) const SHIFT: u32 = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Key {
    pub key: String,
    pub code: String,
    pub vk: u32,

    pub text: Option<String>,
}

impl Key {
    fn named(key: &str, code: &str, vk: u32, text: Option<&str>) -> Self {
        Self {
            key: key.to_owned(),
            code: code.to_owned(),
            vk,
            text: text.map(str::to_owned),
        }
    }

    pub(super) fn character(ch: char) -> Self {
        Self::named(&ch.to_string(), "", 0, None)
    }

    pub(super) fn event(&self, down: bool, modifiers: u32) -> Value {
        let text = self
            .text
            .as_deref()
            .filter(|_| down && modifiers & (CTRL | ALT | META) == 0);
        let mut event = json!({
            "type": match (down, text) {
                (true, Some(_)) => "keyDown",
                (true, None) => "rawKeyDown",
                (false, _) => "keyUp",
            },
            "key": self.key,
            "code": self.code,
            "windowsVirtualKeyCode": self.vk,
            "nativeVirtualKeyCode": self.vk,
            "modifiers": modifiers,
        });
        if let Some(text) = text {
            event["text"] = json!(text);
        }
        event
    }

    pub(super) fn modifier_bit(&self) -> u32 {
        match self.key.as_str() {
            "Alt" => ALT,
            "Control" => CTRL,
            "Meta" => META,
            "Shift" => SHIFT,
            _ => 0,
        }
    }
}

pub(super) fn key_for_char(ch: char) -> Option<Key> {
    let text = ch.to_string();
    let (code, vk) = match ch {
        '\n' | '\r' => return Some(Key::named("Enter", "Enter", 13, Some("\r"))),
        '\t' => return Some(Key::named("Tab", "Tab", 9, None)),
        ' ' => ("Space".to_owned(), 32),
        'a'..='z' | 'A'..='Z' => {
            let upper = ch.to_ascii_uppercase();
            (format!("Key{upper}"), upper as u32)
        }
        '0'..='9' => (format!("Digit{ch}"), ch as u32),
        _ => {
            const SHIFTED_DIGITS: &str = ")!@#$%^&*(";
            if let Some(digit) = SHIFTED_DIGITS.find(ch) {
                (format!("Digit{digit}"), 48 + digit as u32)
            } else {
                let (code, vk) = match ch {
                    ';' | ':' => ("Semicolon", 186),
                    '=' | '+' => ("Equal", 187),
                    ',' | '<' => ("Comma", 188),
                    '-' | '_' => ("Minus", 189),
                    '.' | '>' => ("Period", 190),
                    '/' | '?' => ("Slash", 191),
                    '`' | '~' => ("Backquote", 192),
                    '[' | '{' => ("BracketLeft", 219),
                    '\\' | '|' => ("Backslash", 220),
                    ']' | '}' => ("BracketRight", 221),
                    '\'' | '"' => ("Quote", 222),
                    _ => return None,
                };
                (code.to_owned(), vk)
            }
        }
    };
    Some(Key {
        key: text.clone(),
        code,
        vk,
        text: Some(text),
    })
}

pub(super) fn parse_key(name: &str) -> Result<Key, VantaError> {
    let mut chars = name.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        return key_for_char(ch).ok_or_else(|| unknown(name));
    }
    let lower = name.to_ascii_lowercase();
    if let Some(n) = lower.strip_prefix('f').and_then(|n| n.parse::<u32>().ok())
        && (1..=24).contains(&n)
    {
        let label = format!("F{n}");
        return Ok(Key::named(&label, &label, 111 + n, None));
    }
    let (key, code, vk, text) = match lower.as_str() {
        "enter" | "return" => ("Enter", "Enter", 13, Some("\r")),
        "tab" => ("Tab", "Tab", 9, None),
        "space" => (" ", "Space", 32, Some(" ")),
        "escape" | "esc" => ("Escape", "Escape", 27, None),
        "backspace" => ("Backspace", "Backspace", 8, None),
        "delete" | "del" => ("Delete", "Delete", 46, None),
        "insert" => ("Insert", "Insert", 45, None),
        "home" => ("Home", "Home", 36, None),
        "end" => ("End", "End", 35, None),
        "pageup" => ("PageUp", "PageUp", 33, None),
        "pagedown" => ("PageDown", "PageDown", 34, None),
        "arrowleft" | "left" => ("ArrowLeft", "ArrowLeft", 37, None),
        "arrowup" | "up" => ("ArrowUp", "ArrowUp", 38, None),
        "arrowright" | "right" => ("ArrowRight", "ArrowRight", 39, None),
        "arrowdown" | "down" => ("ArrowDown", "ArrowDown", 40, None),
        "shift" => ("Shift", "ShiftLeft", 16, None),
        "control" | "ctrl" => ("Control", "ControlLeft", 17, None),
        "alt" | "option" => ("Alt", "AltLeft", 18, None),
        "meta" | "cmd" | "command" => ("Meta", "MetaLeft", 91, None),
        "plus" => ("+", "Equal", 187, Some("+")),
        _ => return Err(unknown(name)),
    };
    Ok(Key::named(key, code, vk, text))
}

pub(super) fn parse_chord(chord: &str) -> Result<(Vec<Key>, Key), VantaError> {
    let (head, last) = match chord.strip_suffix('+') {
        Some(head) => (head.strip_suffix('+').unwrap_or(head), "+"),
        None => chord.rsplit_once('+').unwrap_or(("", chord)),
    };
    let modifiers = head
        .split('+')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let key = parse_key(part)?;
            if key.modifier_bit() == 0 {
                return Err(VantaError::new(
                    ErrorCode::InvalidArgument,
                    format!("'{part}' in '{chord}' is not a modifier key"),
                ));
            }
            Ok(key)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut key = parse_key(last)?;
    if modifiers.iter().any(|m| m.modifier_bit() == SHIFT)
        && let Some(text) = &mut key.text
        && text.len() == 1
    {
        text.make_ascii_uppercase();
        if key.key.len() == 1 {
            key.key.make_ascii_uppercase();
        }
    }
    Ok((modifiers, key))
}

fn unknown(name: &str) -> VantaError {
    VantaError::new(ErrorCode::InvalidArgument, format!("unknown key '{name}'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chords_split_into_modifiers_and_key() {
        let (mods, key) = parse_chord("Control+Shift+a").unwrap();
        let bits: u32 = mods.iter().map(Key::modifier_bit).sum();
        assert_eq!(bits, CTRL | SHIFT);
        assert_eq!((key.key.as_str(), key.vk), ("A", 65));
        assert!(key.event(true, bits).get("text").is_none());

        assert_eq!(parse_chord("+").unwrap().1.vk, 187);
        assert_eq!(parse_chord("Control++").unwrap().0.len(), 1);
        assert_eq!(parse_chord("F5").unwrap().1.vk, 116);
        assert!(parse_chord("a+b").is_err());
        assert!(parse_chord("Bogus").is_err());
    }
}
