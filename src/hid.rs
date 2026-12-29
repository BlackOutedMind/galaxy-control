//! Turns input into the reports of a standard Bluetooth keyboard and mouse.

use evdev::KeyCode;

use crate::input::Kind;

/// Describes the reports below to the phone.
#[rustfmt::skip]
pub const REPORT_MAP: &[u8] = &[
    // Report 1, keyboard: modifier bits, a reserved byte, six keys.
    0x05, 0x01, 0x09, 0x06, 0xa1, 0x01, 0x85, 0x01,
    0x05, 0x07, 0x19, 0xe0, 0x29, 0xe7, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02,
    0x75, 0x08, 0x95, 0x01, 0x81, 0x01,
    0x19, 0x00, 0x2a, 0xff, 0x00, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x06, 0x81, 0x00,
    0xc0,
    // Report 2, mouse: five buttons, 16-bit movement, wheel, sideways wheel.
    0x05, 0x01, 0x09, 0x02, 0xa1, 0x01, 0x85, 0x02, 0x09, 0x01, 0xa1, 0x00,
    0x05, 0x09, 0x19, 0x01, 0x29, 0x05, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x05, 0x81, 0x02,
    0x75, 0x03, 0x95, 0x01, 0x81, 0x01,
    0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x16, 0x01, 0x80, 0x26, 0xff, 0x7f, 0x75, 0x10, 0x95, 0x02, 0x81, 0x06,
    0x09, 0x38, 0x15, 0x81, 0x25, 0x7f, 0x75, 0x08, 0x95, 0x01, 0x81, 0x06,
    0x05, 0x0c, 0x0a, 0x38, 0x02, 0x81, 0x06,
    0xc0, 0xc0,
    // Report 3, media keys: one 16-bit usage.
    0x05, 0x0c, 0x09, 0x01, 0xa1, 0x01, 0x85, 0x03,
    0x19, 0x00, 0x2a, 0xff, 0x03, 0x15, 0x00, 0x26, 0xff, 0x03, 0x75, 0x10, 0x95, 0x01, 0x81, 0x00,
    0xc0,
];

pub const REPORTS: usize = 3;

/// A report, with its ID (1 to 3) apart because Bluetooth LE sends it that way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub id: u8,
    pub data: Vec<u8>,
}

/// Usage on the keyboard page.
fn key_usage(key: KeyCode) -> Option<u8> {
    use KeyCode as K;
    const LETTERS: [KeyCode; 26] = [
        K::KEY_A,
        K::KEY_B,
        K::KEY_C,
        K::KEY_D,
        K::KEY_E,
        K::KEY_F,
        K::KEY_G,
        K::KEY_H,
        K::KEY_I,
        K::KEY_J,
        K::KEY_K,
        K::KEY_L,
        K::KEY_M,
        K::KEY_N,
        K::KEY_O,
        K::KEY_P,
        K::KEY_Q,
        K::KEY_R,
        K::KEY_S,
        K::KEY_T,
        K::KEY_U,
        K::KEY_V,
        K::KEY_W,
        K::KEY_X,
        K::KEY_Y,
        K::KEY_Z,
    ];
    if let Some(index) = LETTERS.iter().position(|k| *k == key) {
        return Some(0x04 + index as u8);
    }
    Some(match key {
        // 1 to 9, then 0.
        K(code @ 2..=11) => 0x1e + (code - 2) as u8,
        // F1 to F10.
        K(code @ 59..=68) => 0x3a + (code - 59) as u8,
        K::KEY_ENTER => 0x28,
        K::KEY_ESC => 0x29,
        K::KEY_BACKSPACE => 0x2a,
        K::KEY_TAB => 0x2b,
        K::KEY_SPACE => 0x2c,
        K::KEY_MINUS => 0x2d,
        K::KEY_EQUAL => 0x2e,
        K::KEY_LEFTBRACE => 0x2f,
        K::KEY_RIGHTBRACE => 0x30,
        K::KEY_BACKSLASH => 0x31,
        K::KEY_SEMICOLON => 0x33,
        K::KEY_APOSTROPHE => 0x34,
        K::KEY_GRAVE => 0x35,
        K::KEY_COMMA => 0x36,
        K::KEY_DOT => 0x37,
        K::KEY_SLASH => 0x38,
        K::KEY_CAPSLOCK => 0x39,
        K::KEY_F11 => 0x44,
        K::KEY_F12 => 0x45,
        K::KEY_SYSRQ => 0x46,
        K::KEY_SCROLLLOCK => 0x47,
        K::KEY_PAUSE => 0x48,
        K::KEY_INSERT => 0x49,
        K::KEY_HOME => 0x4a,
        K::KEY_PAGEUP => 0x4b,
        K::KEY_DELETE => 0x4c,
        K::KEY_END => 0x4d,
        K::KEY_PAGEDOWN => 0x4e,
        K::KEY_RIGHT => 0x4f,
        K::KEY_LEFT => 0x50,
        K::KEY_DOWN => 0x51,
        K::KEY_UP => 0x52,
        K::KEY_NUMLOCK => 0x53,
        K::KEY_KPSLASH => 0x54,
        K::KEY_KPASTERISK => 0x55,
        K::KEY_KPMINUS => 0x56,
        K::KEY_KPPLUS => 0x57,
        K::KEY_KPENTER => 0x58,
        K::KEY_KP1 => 0x59,
        K::KEY_KP2 => 0x5a,
        K::KEY_KP3 => 0x5b,
        K::KEY_KP4 => 0x5c,
        K::KEY_KP5 => 0x5d,
        K::KEY_KP6 => 0x5e,
        K::KEY_KP7 => 0x5f,
        K::KEY_KP8 => 0x60,
        K::KEY_KP9 => 0x61,
        K::KEY_KP0 => 0x62,
        K::KEY_KPDOT => 0x63,
        K::KEY_102ND => 0x64,
        K::KEY_COMPOSE => 0x65,
        K::KEY_KPEQUAL => 0x67,
        K::KEY_KPCOMMA => 0x85,
        K::KEY_RO => 0x87,
        K::KEY_KATAKANAHIRAGANA => 0x88,
        K::KEY_YEN => 0x89,
        K::KEY_HENKAN => 0x8a,
        K::KEY_MUHENKAN => 0x8b,
        K::KEY_LEFTCTRL => 0xe0,
        K::KEY_LEFTSHIFT => 0xe1,
        K::KEY_LEFTALT => 0xe2,
        K::KEY_LEFTMETA => 0xe3,
        K::KEY_RIGHTCTRL => 0xe4,
        K::KEY_RIGHTSHIFT => 0xe5,
        K::KEY_RIGHTALT => 0xe6,
        K::KEY_RIGHTMETA => 0xe7,
        _ => return None,
    })
}

/// Usage on the consumer page.
fn media_usage(key: KeyCode) -> Option<u16> {
    use KeyCode as K;
    Some(match key {
        K::KEY_BRIGHTNESSUP => 0x6f,
        K::KEY_BRIGHTNESSDOWN => 0x70,
        K::KEY_NEXTSONG => 0xb5,
        K::KEY_PREVIOUSSONG => 0xb6,
        K::KEY_STOPCD => 0xb7,
        K::KEY_PLAYPAUSE => 0xcd,
        K::KEY_MUTE => 0xe2,
        K::KEY_VOLUMEUP => 0xe9,
        K::KEY_VOLUMEDOWN => 0xea,
        K::KEY_SEARCH => 0x221,
        K::KEY_HOMEPAGE => 0x223,
        K::KEY_BACK => 0x224,
        _ => return None,
    })
}

fn button_bit(key: KeyCode) -> Option<u8> {
    Some(match key {
        KeyCode::BTN_LEFT => 1,
        KeyCode::BTN_RIGHT => 2,
        KeyCode::BTN_MIDDLE => 4,
        KeyCode::BTN_SIDE | KeyCode::BTN_BACK => 8,
        KeyCode::BTN_EXTRA | KeyCode::BTN_FORWARD => 16,
        _ => return None,
    })
}

/// What is pressed on the phone right now.
#[derive(Default)]
pub struct State {
    modifiers: u8,
    keys: Vec<u8>,
    media: Vec<u16>,
    buttons: u8,
    /// Scrolling not sent yet, in 120ths of a notch.
    wheel: (i32, i32),
}

impl State {
    /// Records a key, button or wheel event and returns what to send, if anything.
    pub fn apply(&mut self, kind: Kind) -> Vec<Report> {
        match kind {
            Kind::Key(key, value @ (0 | 1)) => self.key(key, value == 1).into_iter().collect(),
            Kind::Wheel(x, y) => self.scroll(x, y),
            // The phone repeats held keys by itself.
            _ => Vec::new(),
        }
    }

    fn key(&mut self, key: KeyCode, down: bool) -> Option<Report> {
        if let Some(bit) = button_bit(key) {
            let buttons = if down { self.buttons | bit } else { self.buttons & !bit };
            return (std::mem::replace(&mut self.buttons, buttons) != buttons).then(|| self.mouse(0, 0, 0, 0));
        }
        if let Some(usage) = media_usage(key) {
            return hold(&mut self.media, usage, down).then(|| self.consumer());
        }
        let usage = key_usage(key)?;
        let changed = if usage >= 0xe0 {
            let bit = 1 << (usage - 0xe0);
            let modifiers = if down { self.modifiers | bit } else { self.modifiers & !bit };
            std::mem::replace(&mut self.modifiers, modifiers) != modifiers
        } else {
            hold(&mut self.keys, usage, down)
        };
        changed.then(|| self.keyboard())
    }

    fn scroll(&mut self, x: i32, y: i32) -> Vec<Report> {
        self.wheel.0 += x;
        self.wheel.1 += y;
        let mut reports = Vec::new();
        loop {
            let notch = |v: i32| (v / 120).clamp(-127, 127);
            let (x, y) = (notch(self.wheel.0), notch(self.wheel.1));
            if (x, y) == (0, 0) {
                return reports;
            }
            self.wheel.0 -= x * 120;
            self.wheel.1 -= y * 120;
            reports.push(self.mouse(0, 0, y as i8, x as i8));
        }
    }

    /// Whether a mouse button is down.
    pub fn dragging(&self) -> bool {
        self.buttons != 0
    }

    /// Movement since the last report. The buttons stay as they are.
    pub fn movement(&self, mut x: i32, mut y: i32) -> Vec<Report> {
        let mut reports = Vec::new();
        while (x, y) != (0, 0) {
            let part = |v: i32| v.clamp(-32767, 32767);
            reports.push(self.mouse(part(x) as i16, part(y) as i16, 0, 0));
            (x, y) = (x - part(x), y - part(y));
        }
        reports
    }

    /// Lets go of everything, so that nothing stays pressed on the phone.
    pub fn release(&mut self) -> Vec<Report> {
        *self = Self::default();
        vec![self.keyboard(), self.mouse(0, 0, 0, 0), self.consumer()]
    }

    fn keyboard(&self) -> Report {
        let mut data = vec![self.modifiers, 0];
        data.extend(self.keys.iter().take(6));
        data.resize(8, 0);
        Report { id: 1, data }
    }

    fn mouse(&self, x: i16, y: i16, wheel: i8, pan: i8) -> Report {
        let ([x0, x1], [y0, y1]) = (x.to_le_bytes(), y.to_le_bytes());
        Report { id: 2, data: vec![self.buttons, x0, x1, y0, y1, wheel as u8, pan as u8] }
    }

    fn consumer(&self) -> Report {
        Report { id: 3, data: self.media.last().copied().unwrap_or(0).to_le_bytes().to_vec() }
    }
}

/// Adds or removes a held key. Returns false when nothing changed.
fn hold<T: PartialEq>(held: &mut Vec<T>, usage: T, down: bool) -> bool {
    match (held.iter().position(|k| *k == usage), down) {
        (None, true) => held.push(usage),
        (Some(index), false) => {
            held.remove(index);
        }
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(state: &mut State, key: KeyCode, value: i32) -> Vec<Report> {
        state.apply(Kind::Key(key, value))
    }

    #[test]
    fn types_with_modifiers() {
        let mut state = State::default();
        assert_eq!(press(&mut state, KeyCode::KEY_LEFTSHIFT, 1)[0].data, [2, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(press(&mut state, KeyCode::KEY_A, 1)[0].data, [2, 0, 4, 0, 0, 0, 0, 0]);
        assert!(press(&mut state, KeyCode::KEY_A, 2).is_empty(), "the phone repeats keys itself");
        assert_eq!(press(&mut state, KeyCode::KEY_0, 1)[0].data, [2, 0, 4, 0x27, 0, 0, 0, 0]);
        assert_eq!(press(&mut state, KeyCode::KEY_A, 0)[0].data, [2, 0, 0x27, 0, 0, 0, 0, 0]);
        assert!(press(&mut state, KeyCode::KEY_B, 0).is_empty(), "it was never pressed here");
        assert!(press(&mut state, KeyCode::KEY_POWER, 1).is_empty());
    }

    #[test]
    fn moves_clicks_and_scrolls() {
        let mut state = State::default();
        assert_eq!(state.movement(-2, 300)[0].data, [0, 0xfe, 0xff, 0x2c, 1, 0, 0]);
        assert_eq!(state.movement(40_000, 0).len(), 2);
        assert!(state.movement(0, 0).is_empty());
        press(&mut state, KeyCode::BTN_LEFT, 1);
        assert_eq!(state.movement(1, 0)[0].data[0], 1, "dragging keeps the button down");
        assert!(state.apply(Kind::Wheel(0, 60)).is_empty());
        assert_eq!(state.apply(Kind::Wheel(0, 60))[0].data, [1, 0, 0, 0, 0, 1, 0]);
        assert_eq!(state.apply(Kind::Wheel(-120, 0))[0].data, [1, 0, 0, 0, 0, 0, 0xff]);
    }

    #[test]
    fn releases_everything() {
        let mut state = State::default();
        press(&mut state, KeyCode::KEY_A, 1);
        press(&mut state, KeyCode::BTN_RIGHT, 1);
        assert_eq!(press(&mut state, KeyCode::KEY_VOLUMEUP, 1)[0].data, [0xe9, 0]);
        assert!(state.release().iter().all(|r| r.data.iter().all(|b| *b == 0)));
        assert!(press(&mut state, KeyCode::KEY_A, 0).is_empty());
    }

    #[test]
    fn report_map_is_balanced() {
        let (mut at, mut depth) = (0, 0);
        while at < REPORT_MAP.len() {
            match REPORT_MAP[at] & 0xfc {
                0xa0 => depth += 1,
                0xc0 => depth -= 1,
                _ => {}
            }
            at += 1 + [0, 1, 2, 4][usize::from(REPORT_MAP[at] & 3)];
        }
        assert_eq!((at, depth), (REPORT_MAP.len(), 0));
    }
}
