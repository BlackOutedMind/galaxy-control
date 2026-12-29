//! Reads keyboards and mice, and holds them back from the PC while the phone has them.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use evdev::{AbsoluteAxisCode, Device, EventStream, EventSummary, KeyCode, RelativeAxisCode};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, MissedTickBehavior};
use tracing::{debug, info, warn};

use crate::control::Side;
use crate::touchpad::Gesture;

/// How long movement is collected before it is sent, as Samsung's PC client does.
pub const PACE: Duration = Duration::from_millis(6);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// 0 is released, 1 pressed, 2 repeated.
    Key(KeyCode, i32),
    Move(i32, i32),
    /// Right and up are positive, 120 per notch.
    Wheel(i32, i32),
    /// The device was unplugged.
    Gone,
    /// The pointer reached this edge of the PC's screen, and input now comes here.
    Edge(Side),
    /// The desktop took input back.
    Freed,
    /// A touchpad gesture.
    Gesture(Gesture),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Input {
    pub device: u32,
    pub kind: Kind,
}

/// The number for a key in Multi Control. Android's side creates a keyboard that
/// passes on Linux key codes unchanged, so only keys that suit a phone are here.
pub fn key_code(key: KeyCode) -> Option<u16> {
    use KeyCode as K;
    matches!(
        key,
        K(1..=83 | 86..=88)
            | K::KEY_KPENTER
            | K::KEY_RIGHTCTRL
            | K::KEY_KPSLASH
            | K::KEY_SYSRQ
            | K::KEY_RIGHTALT
            | K::KEY_HOME
            | K::KEY_UP
            | K::KEY_PAGEUP
            | K::KEY_LEFT
            | K::KEY_RIGHT
            | K::KEY_END
            | K::KEY_DOWN
            | K::KEY_PAGEDOWN
            | K::KEY_INSERT
            | K::KEY_DELETE
            | K::KEY_LEFTMETA
            | K::KEY_RIGHTMETA
            | K::KEY_COMPOSE
            | K::KEY_MUTE
            | K::KEY_VOLUMEDOWN
            | K::KEY_VOLUMEUP
            | K::KEY_NEXTSONG
            | K::KEY_PLAYPAUSE
            | K::KEY_PREVIOUSSONG
            | K::KEY_BACK
            | K::KEY_HOMEPAGE
            | K(204)
            | K::KEY_KATAKANAHIRAGANA
            | K::KEY_RO
            | K::KEY_HENKAN
            | K::KEY_MUHENKAN
            | K::KEY_YEN
            | K::KEY_KPCOMMA
            | K::KEY_KPEQUAL
    )
    .then_some(key.0)
}

pub fn button(key: KeyCode) -> Option<u8> {
    match key {
        KeyCode::BTN_LEFT => Some(1),
        KeyCode::BTN_RIGHT => Some(2),
        KeyCode::BTN_MIDDLE => Some(3),
        _ => None,
    }
}

/// A key combination such as `leftctrl+leftalt+space`.
#[derive(Debug, Clone)]
pub struct Hotkey(BTreeSet<KeyCode>);

impl std::str::FromStr for Hotkey {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let keys = text
            .split('+')
            .map(|name| {
                let name = name.trim().to_uppercase();
                format!("KEY_{}", name.strip_prefix("KEY_").unwrap_or(&name))
                    .parse()
                    .map_err(|_| anyhow::anyhow!("unknown key {name:?}"))
            })
            .collect::<Result<BTreeSet<KeyCode>>>()?;
        if keys.len() < 2 {
            bail!("use at least two keys, such as leftctrl+leftalt+space");
        }
        Ok(Self(keys))
    }
}

/// Which keys are down across all devices, and when the hotkey completes.
pub struct Held {
    hotkey: Hotkey,
    down: BTreeSet<(u32, KeyCode)>,
}

impl Held {
    pub fn new(hotkey: Hotkey) -> Self {
        Self { hotkey, down: BTreeSet::new() }
    }

    pub fn is_empty(&self) -> bool {
        self.down.is_empty()
    }

    /// Records an event. Returns true when it completes the hotkey.
    pub fn update(&mut self, input: Input) -> bool {
        match input.kind {
            Kind::Key(key, 0) => {
                self.down.remove(&(input.device, key));
                false
            }
            Kind::Key(key, _) => {
                let new = self.down.insert((input.device, key));
                let keys: BTreeSet<KeyCode> = self.down.iter().map(|(_, k)| *k).collect();
                new && keys == self.hotkey.0
            }
            Kind::Gone => {
                self.down.retain(|(device, _)| *device != input.device);
                false
            }
            Kind::Edge(_) | Kind::Freed => {
                self.down.clear();
                false
            }
            _ => false,
        }
    }
}

/// Collects pointer movement so that it leaves at most once every 6 ms.
#[derive(Default)]
pub struct Pacer {
    pending: Option<(i32, i32)>,
    last: Option<Instant>,
}

impl Pacer {
    /// Keeps movement back until `until`.
    pub fn hold(&mut self, until: Instant) {
        self.last = Some(until);
    }

    pub fn add(&mut self, x: i32, y: i32) {
        let (a, b) = self.pending.unwrap_or_default();
        self.pending = Some((a.saturating_add(x), b.saturating_add(y)));
    }

    /// When waiting movement may leave, or `None` when there is none.
    pub fn due(&self) -> Option<Instant> {
        self.pending?;
        Some(self.last.map_or_else(Instant::now, |t| t + PACE))
    }

    /// Takes the movement and the milliseconds since the previous one (0 after a pause).
    pub fn take(&mut self, now: Instant, force: bool) -> Option<(i32, i32, u8)> {
        if !force && self.last.is_some_and(|t| now < t + PACE) {
            return None;
        }
        let (x, y) = self.pending.take()?;
        let elapsed = self.last.map_or(0, |t| u8::try_from((now - t).as_millis()).unwrap_or(0));
        self.last = Some(now);
        Some((x, y, elapsed))
    }
}

/// Keyboards and mice. Touchpads and other absolute devices are left alone.
fn usable(device: &Device) -> bool {
    let absolute = device.supported_absolute_axes().is_some_and(|axes| {
        axes.contains(AbsoluteAxisCode::ABS_X) || axes.contains(AbsoluteAxisCode::ABS_MT_POSITION_X)
    });
    let mouse = device.supported_relative_axes().is_some_and(|axes| axes.contains(RelativeAxisCode::REL_X));
    let keyboard = device.supported_keys().is_some_and(|keys| keys.iter().any(|k| key_code(k).is_some()));
    !absolute && (mouse || keyboard)
}

/// Watches for devices and sends their events. Set `grab` to keep them from the PC.
pub async fn watch(tx: mpsc::Sender<Input>, grab: watch::Receiver<bool>) -> Result<()> {
    let mut open: HashMap<PathBuf, u32> = HashMap::new();
    let mut tasks: JoinSet<PathBuf> = JoinSet::new();
    let mut next = 0;
    let mut scan = tokio::time::interval(Duration::from_secs(2));
    scan.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut first = true;
    loop {
        tokio::select! {
            Some(Ok(path)) = tasks.join_next() => {
                if let Some(device) = open.remove(&path) {
                    tx.send(Input { device, kind: Kind::Gone }).await?;
                }
            }
            _ = scan.tick() => {
                let mut denied = 0;
                for entry in std::fs::read_dir("/dev/input").context("read /dev/input")?.flatten() {
                    let path = entry.path();
                    let is_event = entry.file_name().to_string_lossy().starts_with("event");
                    if !is_event || open.contains_key(&path) {
                        continue;
                    }
                    let device = match Device::open(&path) {
                        Ok(device) => device,
                        Err(error) => {
                            denied += usize::from(error.kind() == std::io::ErrorKind::PermissionDenied);
                            continue;
                        }
                    };
                    if !usable(&device) {
                        continue;
                    }
                    let name = device.name().unwrap_or("unnamed").to_string();
                    let stream = match device.into_event_stream() {
                        Ok(stream) => stream,
                        Err(error) => {
                            warn!("cannot read {name}: {error}");
                            continue;
                        }
                    };
                    info!("using {name}");
                    next += 1;
                    open.insert(path.clone(), next);
                    let (tx, grab, id) = (tx.clone(), grab.clone(), next);
                    tasks.spawn(async move {
                        if let Err(error) = read(stream, id, tx, grab).await {
                            debug!("{name} stopped: {error:#}");
                        }
                        path
                    });
                }
                if first && open.is_empty() {
                    if denied > 0 {
                        bail!("no permission to read /dev/input; add yourself to the `input` group and sign in again");
                    }
                    warn!("no keyboard or mouse found yet");
                }
                first = false;
            }
        }
    }
}

async fn read(
    mut stream: EventStream,
    id: u32,
    tx: mpsc::Sender<Input>,
    mut grab: watch::Receiver<bool>,
) -> Result<()> {
    let has = |axis| stream.device().supported_relative_axes().is_some_and(|axes| axes.contains(axis));
    // Newer mice report the same scroll twice, once per notch and once in finer steps.
    let fine_y = has(RelativeAxisCode::REL_WHEEL_HI_RES);
    let fine_x = has(RelativeAxisCode::REL_HWHEEL_HI_RES);
    let mut grabbed = false;
    loop {
        let wanted = *grab.borrow_and_update();
        if wanted != grabbed {
            let result = if wanted { stream.device_mut().grab() } else { stream.device_mut().ungrab() };
            if let Err(error) = result {
                warn!("could not {} an input device: {error}", if wanted { "take over" } else { "give back" });
            }
            grabbed = wanted;
        }
        let event = tokio::select! {
            changed = grab.changed() => { changed?; continue; }
            event = stream.next_event() => event?,
        };
        let kind = match event.destructure() {
            EventSummary::Key(_, key, value) => Kind::Key(key, value),
            EventSummary::RelativeAxis(_, axis, value) => match axis {
                RelativeAxisCode::REL_X => Kind::Move(value, 0),
                RelativeAxisCode::REL_Y => Kind::Move(0, value),
                RelativeAxisCode::REL_WHEEL_HI_RES => Kind::Wheel(0, value),
                RelativeAxisCode::REL_HWHEEL_HI_RES => Kind::Wheel(value, 0),
                RelativeAxisCode::REL_WHEEL if !fine_y => Kind::Wheel(0, value * 120),
                RelativeAxisCode::REL_HWHEEL if !fine_x => Kind::Wheel(value * 120, 0),
                _ => continue,
            },
            _ => continue,
        };
        tx.send(Input { device: id, kind }).await?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(device: u32, key: KeyCode, value: i32) -> Input {
        Input { device, kind: Kind::Key(key, value) }
    }

    #[test]
    fn maps_keys() {
        assert_eq!(key_code(KeyCode::KEY_A), Some(0x1e));
        assert_eq!(key_code(KeyCode::KEY_F12), Some(0x58));
        assert_eq!(key_code(KeyCode::KEY_102ND), Some(0x56));
        assert_eq!(key_code(KeyCode::KEY_LEFT), Some(105));
        assert_eq!(key_code(KeyCode::KEY_LEFTMETA), Some(125));
        assert_eq!(key_code(KeyCode::KEY_POWER), None);
        assert_eq!(key_code(KeyCode::BTN_LEFT), None);
    }

    #[test]
    fn hotkey_needs_exactly_its_keys() {
        let hotkey: Hotkey = "leftctrl+LeftAlt+space".parse().unwrap();
        assert!("space".parse::<Hotkey>().is_err());
        assert!("leftctrl+nonsense".parse::<Hotkey>().is_err());
        let mut held = Held::new(hotkey);
        assert!(!held.update(key(1, KeyCode::KEY_LEFTCTRL, 1)));
        assert!(!held.update(key(2, KeyCode::KEY_LEFTALT, 1)));
        assert!(held.update(key(1, KeyCode::KEY_SPACE, 1)));
        assert!(!held.update(key(1, KeyCode::KEY_SPACE, 2)), "repeats do not toggle again");
        held.update(key(1, KeyCode::KEY_SPACE, 0));
        held.update(key(1, KeyCode::KEY_X, 1));
        assert!(!held.update(key(1, KeyCode::KEY_SPACE, 1)));
        held.update(Input { device: 1, kind: Kind::Gone });
        held.update(key(2, KeyCode::KEY_LEFTALT, 0));
        assert!(held.is_empty());
    }

    #[tokio::test]
    async fn paces_movement_and_keeps_the_tail() {
        let mut pacer = Pacer::default();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        assert!(pacer.due().is_none());
        pacer.add(1, -2);
        assert_eq!(pacer.take(at(0), false), Some((1, -2, 0)));
        pacer.add(3, 2);
        pacer.add(-1, 4);
        assert_eq!(pacer.take(at(5), false), None);
        assert_eq!(pacer.due(), Some(at(6)));
        assert_eq!(pacer.take(at(7), false), Some((2, 6, 7)));
        pacer.add(2, 3);
        assert_eq!(pacer.take(at(8), true), Some((2, 3, 1)));
        pacer.add(5, 1);
        assert_eq!(pacer.take(at(2000), false), Some((5, 1, 0)));
    }
}
