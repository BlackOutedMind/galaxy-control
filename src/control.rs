//! Multi Control messages: who has the pointer, screen layout, and input packets.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{debug, warn};

use crate::input::{Kind, button, key_code};

const BUFFER_LIMIT: usize = 1024 * 1024;
/// How far from its edge the pointer appears on the phone.
const MARGIN: i64 = 20;
/// A layout that arrives this soon after ours is the one the phone remembered.
const STALE: Duration = Duration::from_secs(3);
/// The phone reads this exact movement as "clear the pointer queue".
const RESERVED: (i32, i32) = (-100, -100);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Left,
    Right,
    Above,
    Below,
}

#[derive(Debug, PartialEq)]
pub enum Action {
    Send(Vec<u8>),
    /// The phone's screen is known, so control can start.
    Ready,
    /// The phone was moved to another side on the phone itself.
    Moved(Side),
    /// The pointer left the phone's screen.
    FocusReturned,
    Disconnected,
}

struct Phone {
    id: String,
    display: Value,
    width: i64,
    height: i64,
}

pub struct Control {
    own_id: String,
    screen: (i64, i64),
    side: Side,
    phone: Option<Phone>,
    buffer: Vec<u8>,
    last_layout: Option<Value>,
    /// When the phone was last told its side.
    told: Option<Instant>,
    /// Whether `side` is only a guess, so that the phone may know better.
    pub guessed: bool,
    resends: u8,
    sequence: u64,
    controlling: bool,
    keys: BTreeSet<u16>,
    buttons: BTreeSet<u8>,
    /// Scrolling that is not a whole wheel step yet, 120 per step.
    wheel: (i32, i32),
    /// What the phone takes for one wheel step.
    pub wheel_step: i32,
}

/// Samsung's device ID: Java's `String.hashCode` of the Bluetooth address.
pub fn device_id(address: &str) -> String {
    address
        .trim()
        .to_lowercase()
        .encode_utf16()
        .fold(0i32, |hash, c| hash.wrapping_mul(31).wrapping_add(c as i32))
        .to_string()
}

impl Control {
    pub fn new(address: &str, screen: (u32, u32), side: Side) -> Self {
        Self {
            own_id: device_id(address),
            screen: (screen.0.into(), screen.1.into()),
            side,
            phone: None,
            buffer: Vec::new(),
            last_layout: None,
            told: None,
            guessed: false,
            resends: 0,
            sequence: 0,
            controlling: false,
            keys: BTreeSet::new(),
            buttons: BTreeSet::new(),
            wheel: (0, 0),
            wheel_step: 1,
        }
    }

    pub fn controlling(&self) -> bool {
        self.controlling
    }

    fn message(&self, name: &str, param: Value) -> Vec<u8> {
        let mut out = json!({"MSG": name, "PARAM": param, "FROM": self.own_id}).to_string().into_bytes();
        out.push(b'\n');
        out
    }

    /// The size this PC claims. The pointer only comes back where the screens
    /// touch, so that edge is at least as long as the phone's.
    fn extent(&self) -> (i64, i64) {
        let (width, height) = self.screen;
        match (&self.phone, self.side) {
            (None, _) => (width, height),
            (Some(phone), Side::Left | Side::Right) => (width, height.max(phone.height)),
            (Some(phone), Side::Above | Side::Below) => (width.max(phone.width), height),
        }
    }

    fn own_display(&self) -> Value {
        let (right, bottom) = self.extent();
        json!({
            "DEVICE_ID": self.own_id, "DEVICE_TYPE": 5, "DISPLAY_NUMBER": 1,
            "LEFT": 0, "TOP": 0, "RIGHT": right, "BOTTOM": bottom, "ROTATION": 0,
        })
    }

    /// The first messages of a session.
    pub fn introduce(&self) -> Vec<Vec<u8>> {
        let information = json!({
            "DEVICE_LIST": [self.own_display()],
            "MC_VERSION_LIST": [{
                "DEVICE_ID": self.own_id, "APP_VERSION": "0.5.19",
                "PROTOCOL_VERSION": 1.7, "MIN_PROTOCOL_VERSION": 0.0,
                "FEATURES": {
                    "FEATURE_INPUT": 1, "FEATURE_WIFI_DIRECT": 0, "FEATURE_FOLDER_DND": 0,
                    "FEATURE_MULTI_CONNECTION": 0, "FEATURE_ALIVE_CHECK": 1,
                    "FEATURE_FOCUS_SEQ": 1, "FEATURE_CCP_SUPPORT": 0,
                },
            }],
            "STATUS_LIST": [{"DEVICE_ID": self.own_id, "STATUS": 0, "FDS_STATUS": 1}],
            "CONNECTION_TYPE": 0,
        });
        let network = json!({"NETWORK_INFO": {"DEVICE_ID": self.own_id, "IS_MCC": 0}});
        vec![self.message("DEVICE_INFORMATION", information), self.message("NETWORK_INFORMATION", network)]
    }

    pub fn receive(&mut self, data: &[u8]) -> Result<Vec<Action>> {
        ensure!(self.buffer.len() + data.len() <= BUFFER_LIMIT, "the phone sent an oversized message");
        self.buffer.extend(data);
        let mut actions = Vec::new();
        // Messages end with a newline, but Android sometimes leaves out the last one.
        while let Some(end) = self.buffer.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.buffer.drain(..=end).collect();
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            match serde_json::from_slice(&line) {
                Ok(value) => self.handle(&value, &mut actions),
                Err(error) => warn!("skipping an unreadable message from the phone: {error}"),
            }
        }
        if self.buffer.trim_ascii_end().ends_with(b"}")
            && let Ok(value) = serde_json::from_slice::<Value>(&self.buffer)
        {
            self.buffer.clear();
            self.handle(&value, &mut actions);
        }
        Ok(actions)
    }

    fn handle(&mut self, message: &Value, actions: &mut Vec<Action>) {
        let name = message["MSG"].as_str().unwrap_or("");
        let param = &message["PARAM"];
        debug!("phone message {name}");
        match name {
            "MSG_ALIVE_CHECK" => actions.push(Action::Send(self.message("MSG_ACK_ALIVE_CHECK", json!({})))),
            "DEVICE_INFORMATION" | "DEVICE_LAYOUT_CHANGED" => {
                if name == "DEVICE_LAYOUT_CHANGED"
                    && self.last_layout.is_some()
                    && let Some(side) = self.side_in(&param["DEVICE_LIST"])
                    && side != self.side
                {
                    let stale = self.told.is_some_and(|told| told.elapsed() < STALE);
                    if self.guessed || !stale {
                        self.side = side;
                        actions.push(Action::Moved(side));
                    } else if self.resends < 5 {
                        debug!("the phone remembered another side; telling it again");
                        self.resends += 1;
                        self.last_layout = None;
                    }
                }
                if self.remember_phone(&param["DEVICE_LIST"]) {
                    actions.push(Action::Ready);
                }
                actions.extend(self.layout().map(Action::Send));
                // A phone whose service started late keeps asking until it has our details.
                if name == "DEVICE_INFORMATION" && !self.controlling && self.resends < 5 {
                    self.resends += 1;
                    actions.extend(self.introduce().into_iter().map(Action::Send));
                }
            }
            "FOCUS_DEVICE_CHANGED" => {
                // Both sides count handovers together, and the phone ignores one
                // that is not newer than the last, its own included.
                let theirs = param["SEQ"].as_u64().filter(|sequence| *sequence < 1 << 31).unwrap_or(0);
                self.sequence = theirs.max(self.sequence + 1);
                debug!("handover number {:?} from the phone, now at {}", param["SEQ"], self.sequence);
                if param["TARGET"] == self.own_id {
                    actions.push(Action::FocusReturned);
                }
            }
            "REQUEST_DISCONNECTION" => actions.push(Action::Disconnected),
            _ => {}
        }
    }

    /// The side of this PC that a layout puts the phone on.
    fn side_in(&self, list: &Value) -> Option<Side> {
        let phone = self.phone.as_ref()?;
        let find = |id: &str| list.as_array()?.iter().find(|d| d["DEVICE_ID"] == id);
        let (own, other) = (find(&self.own_id)?, find(&phone.id)?);
        let edge = |display: &Value, key: &str| display[key].as_i64();
        if edge(other, "RIGHT")? <= edge(own, "LEFT")? {
            Some(Side::Left)
        } else if edge(other, "LEFT")? >= edge(own, "RIGHT")? {
            Some(Side::Right)
        } else if edge(other, "BOTTOM")? <= edge(own, "TOP")? {
            Some(Side::Above)
        } else if edge(other, "TOP")? >= edge(own, "BOTTOM")? {
            Some(Side::Below)
        } else {
            None
        }
    }

    /// Returns true the first time the phone's screen becomes known.
    fn remember_phone(&mut self, list: &Value) -> bool {
        let others: Vec<&Value> =
            list.as_array().into_iter().flatten().filter(|d| d["DEVICE_ID"] != self.own_id).collect();
        let Some(display) = others.iter().find(|d| d["DEVICE_TYPE"] == 1).or(others.first()) else {
            return false;
        };
        let Some(id) = display["DEVICE_ID"].as_str() else { return false };
        let side = |key: &str| display[key].as_i64();
        let size = |low, high, fallback| match (side(low), side(high)) {
            (Some(a), Some(b)) => b.saturating_sub(a).clamp(1, 100_000),
            _ => fallback,
        };
        let first = self.phone.is_none();
        self.phone = Some(Phone {
            id: id.to_string(),
            width: size("LEFT", "RIGHT", 1080),
            height: size("TOP", "BOTTOM", 2400),
            display: (*display).clone(),
        });
        first
    }

    /// Tells the phone where it sits next to this PC's screen, when that changed.
    fn layout(&mut self) -> Option<Vec<u8>> {
        let phone = self.phone.as_ref()?;
        let (width, height) = self.extent();
        let (left, top) = match self.side {
            Side::Left => (-phone.width, (height - phone.height) / 2),
            Side::Right => (width, (height - phone.height) / 2),
            Side::Above => ((width - phone.width) / 2, -phone.height),
            Side::Below => ((width - phone.width) / 2, height),
        };
        let mut display = phone.display.clone();
        display["LEFT"] = left.into();
        display["TOP"] = top.into();
        display["RIGHT"] = (left + phone.width).into();
        display["BOTTOM"] = (top + phone.height).into();
        let list = json!({"DEVICE_LIST": [self.own_display(), display]});
        if self.last_layout.as_ref() == Some(&list) {
            return None;
        }
        self.last_layout = Some(list.clone());
        self.told = Some(Instant::now());
        Some(self.message("DEVICE_LAYOUT_CHANGED", list))
    }

    /// Puts the phone on `side` and returns what to tell it, if that is new.
    pub fn place(&mut self, side: Side) -> Option<Vec<u8>> {
        self.side = side;
        self.guessed = false;
        self.layout()
    }

    fn focus(&mut self, target: &str, x: i64, y: i64) -> Vec<u8> {
        self.sequence += 1;
        let sequence = self.sequence;
        self.message("FOCUS_DEVICE_CHANGED", json!({"TARGET": target, "X": x, "Y": y, "SEQ": sequence}))
    }

    /// Moves the pointer to the middle of the phone. `None` until its screen is known.
    pub fn take(&mut self) -> Option<Vec<u8>> {
        let phone = self.phone.as_ref()?;
        let (id, x, y) = (phone.id.clone(), phone.width / 2, phone.height / 2);
        self.controlling = true;
        Some(self.focus(&id, x, y))
    }

    /// Moves the pointer to the phone's edge facing this PC, with the phone on
    /// `side`. Empty until its screen is known.
    pub fn enter(&mut self, side: Side) -> Vec<Vec<u8>> {
        let layout = self.place(side);
        let Some(phone) = &self.phone else { return Vec::new() };
        let (id, middle) = (phone.id.clone(), (phone.width / 2, phone.height / 2));
        let (x, y) = match side {
            Side::Left => (phone.width - MARGIN, middle.1),
            Side::Right => (MARGIN, middle.1),
            Side::Above => (middle.0, phone.height - MARGIN),
            Side::Below => (middle.0, MARGIN),
        };
        self.controlling = true;
        layout.into_iter().chain([self.focus(&id, x, y)]).collect()
    }

    /// The packet for a key, button or wheel event, if the phone understands it.
    pub fn translate(&mut self, kind: Kind) -> Option<Vec<u8>> {
        match kind {
            Kind::Wheel(x, y) => self.scroll(x, y),
            Kind::Key(key, value) => match (button(key), key_code(key)) {
                (Some(button), _) => self.click(button, value != 0),
                (_, Some(code)) => self.key(code, value != 0),
                _ => None,
            },
            _ => None,
        }
    }

    /// Lets go of anything still held and, unless the phone already did so, hands focus back.
    pub fn release(&mut self, tell_phone: bool) -> Vec<Vec<u8>> {
        if !std::mem::take(&mut self.controlling) {
            return Vec::new();
        }
        let mut out = self.let_go();
        if tell_phone {
            let own = self.own_id.clone();
            out.push(self.focus(&own, 0, 0));
        }
        out
    }

    /// Lets go of anything still held, without leaving the phone.
    pub fn let_go(&mut self) -> Vec<Vec<u8>> {
        let keys = std::mem::take(&mut self.keys).into_iter().map(|k| key(k, false));
        let buttons = std::mem::take(&mut self.buttons).into_iter().map(|b| click(b, false));
        keys.chain(buttons).collect()
    }

    pub fn key(&mut self, code: u16, down: bool) -> Option<Vec<u8>> {
        // Only release what the phone saw pressed.
        // Repeats of a held key go through as further presses.
        let known = if down { true | self.keys.insert(code) } else { self.keys.remove(&code) };
        known.then(|| key(code, down))
    }

    /// Samsung's virtual mouse has a wheel that only turns by whole steps, so this
    /// gathers finer scrolling until there is one.
    fn scroll(&mut self, x: i32, y: i32) -> Option<Vec<u8>> {
        let gather = |rest: &mut i32, value: i32| {
            // Turning around takes effect at once.
            *rest = if rest.signum() * value.signum() < 0 { value } else { *rest + value };
            let steps = *rest / 120;
            *rest %= 120;
            steps * self.wheel_step
        };
        let (x, y) = (gather(&mut self.wheel.0, x), gather(&mut self.wheel.1, y));
        match (x, y) {
            (0, 0) => None,
            // The phone would drop the vertical part of a packet with both.
            (_, 0) => Some(wheel(x, 0)),
            _ => Some(wheel(0, y)),
        }
    }

    pub fn click(&mut self, button: u8, down: bool) -> Option<Vec<u8>> {
        let known = if down { self.buttons.insert(button) } else { self.buttons.remove(&button) };
        known.then(|| click(button, down))
    }
}

fn key(code: u16, down: bool) -> Vec<u8> {
    let [high, low] = code.to_be_bytes();
    vec![b'K', !down as u8, high, low]
}

fn click(button: u8, down: bool) -> Vec<u8> {
    vec![b'C', !down as u8, button]
}

fn vector(kind: u8, x: i32, y: i32, elapsed: u8) -> Vec<u8> {
    let clamp = |v: i32| (v.clamp(i16::MIN.into(), i16::MAX.into()) as i16).to_be_bytes();
    let (x, y) = (clamp(x), clamp(y));
    vec![kind, x[0], x[1], y[0], y[1], elapsed]
}

/// Scrolling in whole wheel steps; positive is right and up.
fn wheel(x: i32, y: i32) -> Vec<u8> {
    vector(b'W', x, y, 0)
}

pub fn motion(x: i32, y: i32, elapsed: u8) -> Vec<Vec<u8>> {
    if (x, y) == RESERVED {
        return vec![vector(b'M', x / 2, y / 2, elapsed), vector(b'M', x / 2, y / 2, 0)];
    }
    vec![vector(b'M', x, y, elapsed)]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(bytes: &[u8]) -> Value {
        assert_eq!(bytes.last(), Some(&b'\n'));
        serde_json::from_slice(bytes).unwrap()
    }

    fn information() -> Vec<u8> {
        json!({"MSG": "DEVICE_INFORMATION", "FROM": "9", "PARAM": {"DEVICE_LIST": [
            {"DEVICE_ID": "9", "DEVICE_TYPE": 1, "LEFT": 0, "TOP": 0, "RIGHT": 1968, "BOTTOM": 2184, "X": 1}
        ]}})
        .to_string()
        .into_bytes()
    }

    #[test]
    fn matches_the_mac_projects_packets() {
        assert_eq!(device_id("01:02:03:04:05:06"), "564055901");
        assert_eq!(device_id(" AA:BB:CC:DD:EE:FF "), device_id("aa:bb:cc:dd:ee:ff"));
        assert_eq!(key(105, true), [75, 0, 0, 105]);
        assert_eq!(key(0x1e, false), [75, 1, 0, 30]);
        assert_eq!(click(2, true), [67, 0, 2]);
        assert_eq!(motion(-1, 256, 0), [[77, 255, 255, 1, 0, 0]]);
        assert_eq!(wheel(90000, -90000), [87, 127, 255, 128, 0, 0]);
        assert_eq!(motion(1, -1, 6), [[77, 0, 1, 255, 255, 6]]);
        assert_eq!(motion(-100, -100, 6), [[77, 255, 206, 255, 206, 6], [77, 255, 206, 255, 206, 0]]);
    }

    #[test]
    fn places_the_phone_and_tells_it_once() {
        let mut control = Control::new("01:02:03:04:05:06", (1920, 1080), Side::Left);
        assert!(control.take().is_none());
        let mut data = information();
        let tail = data.split_off(20);
        assert!(control.receive(&data).unwrap().is_empty());
        let actions = control.receive(&tail).unwrap();
        assert_eq!(actions[0], Action::Ready);
        let Action::Send(layout) = &actions[1] else { panic!() };
        let phone = &text(layout)["PARAM"]["DEVICE_LIST"][1];
        assert_eq!((&phone["LEFT"], &phone["RIGHT"], &phone["TOP"]), (&json!(-1968), &json!(0), &json!(0)));
        assert_eq!(phone["X"], 1);
        // The repeat carries our details again but no second layout.
        let again = control.receive(&information()).unwrap();
        assert_eq!(again.len(), 2);
    }

    #[test]
    fn scrolls_in_whole_steps() {
        let mut control = Control::new("01:02:03:04:05:06", (1920, 1080), Side::Right);
        assert_eq!(control.scroll(0, 80), None);
        assert_eq!(control.scroll(0, 80), Some(wheel(0, 1)));
        assert_eq!(control.scroll(0, -100), None, "what was left does not hold up turning around");
        assert_eq!(control.scroll(0, -20), Some(wheel(0, -1)));
        control.wheel_step = 120;
        assert_eq!(control.scroll(-240, 0), Some(wheel(-240, 0)));
    }

    #[test]
    fn enters_at_the_edge_facing_the_pc() {
        let mut control = Control::new("01:02:03:04:05:06", (1920, 1080), Side::Right);
        assert!(control.enter(Side::Left).is_empty());
        control.receive(&information()).unwrap();
        let messages = control.enter(Side::Left);
        assert!(messages.len() == 1 && control.controlling(), "the side was already known");
        assert_eq!(text(&messages[0])["PARAM"]["X"], 1948);
        let messages = control.enter(Side::Above);
        assert_eq!(text(&messages[0])["PARAM"]["DEVICE_LIST"][0]["RIGHT"], 1968);
        assert_eq!(text(&messages[1])["PARAM"]["Y"], 2164);
    }

    #[test]
    fn follows_a_move_made_on_the_phone() {
        let mut control = Control::new("01:02:03:04:05:06", (1920, 1080), Side::Right);
        control.receive(&information()).unwrap();
        let layout = |phone: i64| {
            let own = json!({"DEVICE_ID": "564055901", "LEFT": 0, "TOP": 0, "RIGHT": 1920, "BOTTOM": 2184});
            let phone = json!({"DEVICE_ID": "9", "DEVICE_TYPE": 1,
                "LEFT": phone, "TOP": 0, "RIGHT": phone + 1968, "BOTTOM": 2184, "X": 1});
            json!({"MSG": "DEVICE_LAYOUT_CHANGED", "PARAM": {"DEVICE_LIST": [own, phone]}}).to_string()
        };
        assert!(control.receive(layout(1920).as_bytes()).unwrap().is_empty(), "nothing moved");
        let moved = layout(-1968);
        let again = control.receive(moved.as_bytes()).unwrap();
        assert!(matches!(&again[..], [Action::Send(_)]), "an old layout loses against the one just sent");
        control.told = Some(Instant::now() - STALE);
        assert_eq!(control.receive(moved.as_bytes()).unwrap()[0], Action::Moved(Side::Left));
        let mut control = Control::new("01:02:03:04:05:06", (1920, 1080), Side::Right);
        control.guessed = true;
        control.receive(&information()).unwrap();
        assert_eq!(control.receive(moved.as_bytes()).unwrap()[0], Action::Moved(Side::Left), "better than a guess");
    }

    #[test]
    fn returns_focus_and_lets_go_of_held_input() {
        let mut control = Control::new("01:02:03:04:05:06", (1920, 1080), Side::Right);
        control.receive(&information()).unwrap();
        let take = text(&control.take().unwrap());
        assert_eq!((&take["PARAM"]["TARGET"], &take["PARAM"]["X"]), (&json!("9"), &json!(984)));
        assert!(control.key(0x1e, false).is_none());
        control.key(0x2a, true);
        control.click(1, true);
        let back = json!({"MSG": "FOCUS_DEVICE_CHANGED", "PARAM": {"TARGET": "564055901"}}).to_string() + "\n{bad\n";
        assert_eq!(control.receive(back.as_bytes()).unwrap(), [Action::FocusReturned]);
        assert_eq!(control.release(false), [key(0x2a, false), click(1, false)]);
        assert!(control.release(true).is_empty());
        control.take();
        let release = control.release(true);
        assert_eq!(text(&release[0])["PARAM"]["TARGET"], "564055901");
        assert_eq!(text(&release[0])["PARAM"]["SEQ"], 4, "one of ours, the phone's, and two of ours");
    }
}
