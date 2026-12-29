//! Reads touchpad gestures that the desktop does not pass on: three fingers, and
//! where on the touchpad two fingers started. It only looks on; the desktop
//! keeps using the touchpad as usual.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Result, anyhow};
use evdev::{AbsoluteAxisCode, Device, EventStream, EventSummary, PropType, SynchronizationCode};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tracing::{debug, info};

/// What to do on the device in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gesture {
    Home,
    SplitScreen,
    Notifications,
    QuickPanel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Touch {
    Did(Gesture),
    /// Three or more fingers left the touchpad.
    Lifted,
}

/// How close to the side of the touchpad a finger has to start, in millimetres.
const EDGE: f32 = 12.0;
/// How far fingers have to move, in millimetres.
const FAR_ENOUGH: f32 = 12.0;

/// One axis of the touchpad.
#[derive(Clone, Copy)]
struct Axis {
    low: f32,
    high: f32,
    per_mm: f32,
}

impl Axis {
    /// Some touchpads do not tell their size, so assume a usual one.
    fn new(low: i32, high: i32, per_mm: i32, usual_mm: f32) -> Self {
        let (low, high) = (low as f32, high as f32);
        let per_mm = if per_mm > 0 { per_mm as f32 } else { ((high - low) / usual_mm).max(0.1) };
        Self { low, high, per_mm }
    }
}

#[derive(Default, Clone, Copy)]
struct Finger {
    start: (f32, f32),
    at: (f32, f32),
}

struct Tracker {
    x: Axis,
    y: Axis,
    slot: i32,
    fingers: BTreeMap<i32, Finger>,
    /// Fingers at the last frame, and the most since the touchpad was free.
    count: usize,
    most: usize,
    /// Where two fingers started, if at a side.
    from: Option<Gesture>,
    done: bool,
}

impl Tracker {
    fn new(x: Axis, y: Axis, slot: i32) -> Self {
        Self { x, y, slot, fingers: BTreeMap::new(), count: 0, most: 0, from: None, done: false }
    }

    fn change(&mut self, axis: AbsoluteAxisCode, value: i32) {
        match axis {
            AbsoluteAxisCode::ABS_MT_SLOT => self.slot = value,
            AbsoluteAxisCode::ABS_MT_TRACKING_ID if value < 0 => {
                self.fingers.remove(&self.slot);
            }
            AbsoluteAxisCode::ABS_MT_TRACKING_ID => {
                self.fingers.insert(self.slot, Finger::default());
            }
            AbsoluteAxisCode::ABS_MT_POSITION_X => {
                if let Some(finger) = self.fingers.get_mut(&self.slot) {
                    finger.at.0 = value as f32;
                }
            }
            AbsoluteAxisCode::ABS_MT_POSITION_Y => {
                if let Some(finger) = self.fingers.get_mut(&self.slot) {
                    finger.at.1 = value as f32;
                }
            }
            _ => {}
        }
    }

    /// Whether two fingers started at a side, so that they do not scroll down.
    fn at_side(&self) -> bool {
        self.from.is_some()
    }

    /// Looks at the fingers after a complete set of changes.
    fn frame(&mut self) -> Option<Touch> {
        let count = self.fingers.len();
        if count > self.count {
            if self.count == 0 {
                (self.most, self.done) = (0, false);
            }
            self.fingers.values_mut().for_each(|finger| finger.start = finger.at);
            self.from = if count == 2 { self.side() } else { None };
            self.most = self.most.max(count);
        }
        self.count = count;
        if count == 0 {
            let many = self.most >= 3;
            self.most = 0;
            return many.then_some(Touch::Lifted);
        }
        if self.done || count != self.most {
            return None;
        }
        let mean = |of: fn(&Finger) -> f32| self.fingers.values().map(of).sum::<f32>() / count as f32;
        let right = mean(|f| f.at.0 - f.start.0) / self.x.per_mm;
        let down = mean(|f| f.at.1 - f.start.1) / self.y.per_mm;
        let gesture = match (count, self.from) {
            (3, _) if -down >= FAR_ENOUGH && -down > 1.5 * right.abs() => Gesture::Home,
            (2, Some(gesture)) if down >= FAR_ENOUGH && down > 1.5 * right.abs() => gesture,
            _ => return None,
        };
        self.done = true;
        Some(Touch::Did(gesture))
    }

    fn side(&self) -> Option<Gesture> {
        let near = |edge: f32| self.fingers.values().any(|f| (f.at.0 - edge).abs() <= EDGE * self.x.per_mm);
        match (near(self.x.low), near(self.x.high)) {
            (true, false) => Some(Gesture::Notifications),
            (false, true) => Some(Gesture::QuickPanel),
            _ => None,
        }
    }
}

fn is_touchpad(device: &Device) -> bool {
    device.properties().contains(PropType::POINTER)
        && device.supported_absolute_axes().is_some_and(|axes| axes.contains(AbsoluteAxisCode::ABS_MT_POSITION_X))
}

fn open(path: &Path) -> Result<Option<(EventStream, Tracker)>> {
    let device = Device::open(path)?;
    if !is_touchpad(&device) {
        return Ok(None);
    }
    let axes: BTreeMap<u16, _> = device.get_absinfo()?.map(|(axis, info)| (axis.0, info)).collect();
    let axis = |code: AbsoluteAxisCode, usual| {
        let info = axes.get(&code.0).ok_or_else(|| anyhow!("it does not tell its size"))?;
        anyhow::Ok(Axis::new(info.minimum(), info.maximum(), info.resolution(), usual))
    };
    let slot = axes.get(&AbsoluteAxisCode::ABS_MT_SLOT.0).map_or(0, |info| info.value());
    let tracker = Tracker::new(
        axis(AbsoluteAxisCode::ABS_MT_POSITION_X, 110.0)?,
        axis(AbsoluteAxisCode::ABS_MT_POSITION_Y, 70.0)?,
        slot,
    );
    Ok(Some((device.into_event_stream()?, tracker)))
}

/// Reports gestures of all touchpads. `at_side` is set while two fingers that
/// started at a side are down, and until the next touch.
pub async fn watch(tx: mpsc::UnboundedSender<Touch>, at_side: Arc<AtomicBool>) {
    let mut known: BTreeSet<PathBuf> = BTreeSet::new();
    let mut tasks: JoinSet<PathBuf> = JoinSet::new();
    let mut scan = tokio::time::interval(Duration::from_secs(5));
    let mut told = false;
    loop {
        tokio::select! {
            Some(Ok(path)) = tasks.join_next() => {
                known.remove(&path);
            }
            _ = scan.tick() => {
                let entries = std::fs::read_dir("/dev/input").into_iter().flatten().flatten();
                let mut denied = false;
                for path in entries.map(|entry| entry.path()) {
                    let name = path.file_name().unwrap_or_default().to_string_lossy();
                    if !name.starts_with("event") || known.contains(&path) {
                        continue;
                    }
                    match open(&path) {
                        Ok(Some((stream, tracker))) => {
                            debug!("watching a touchpad for gestures");
                            known.insert(path.clone());
                            let (tx, at_side) = (tx.clone(), at_side.clone());
                            tasks.spawn(async move {
                                if let Err(error) = read(stream, tracker, tx, at_side).await {
                                    debug!("a touchpad stopped: {error:#}");
                                }
                                path
                            });
                        }
                        Ok(None) => {
                            known.insert(path);
                        }
                        Err(error) => {
                            let kind = error.downcast_ref::<std::io::Error>().map(std::io::Error::kind);
                            denied |= kind == Some(std::io::ErrorKind::PermissionDenied);
                        }
                    }
                }
                if denied && !std::mem::replace(&mut told, true) {
                    info!("some touchpad gestures need your user to be in the `input` group");
                }
            }
        }
    }
}

async fn read(
    mut stream: EventStream,
    mut tracker: Tracker,
    tx: mpsc::UnboundedSender<Touch>,
    at_side: Arc<AtomicBool>,
) -> Result<()> {
    loop {
        match stream.next_event().await?.destructure() {
            EventSummary::AbsoluteAxis(_, axis, value) => tracker.change(axis, value),
            EventSummary::Synchronization(_, SynchronizationCode::SYN_REPORT, _) => {
                let before = tracker.count;
                let touch = tracker.frame();
                // Scrolling arrives a little later than this, also after the end.
                if tracker.count > before {
                    at_side.store(tracker.at_side(), Ordering::Relaxed);
                }
                if let Some(touch) = touch {
                    debug!("touchpad: {touch:?}");
                    tx.send(touch)?;
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Puts fingers down at `starts` in mm on a 110 by 70 mm touchpad, moves
    /// them by `by` and lifts them.
    fn swipe(starts: &[(i32, i32)], by: (i32, i32)) -> Vec<Touch> {
        use AbsoluteAxisCode as A;
        let mut t = Tracker::new(Axis::new(0, 1100, 10, 0.0), Axis::new(0, 700, 0, 70.0), 0);
        let mut seen = Vec::new();
        for (slot, (x, y)) in starts.iter().enumerate() {
            for (axis, value) in [
                (A::ABS_MT_SLOT, slot as i32),
                (A::ABS_MT_TRACKING_ID, 7),
                (A::ABS_MT_POSITION_X, x * 10),
                (A::ABS_MT_POSITION_Y, y * 10),
            ] {
                t.change(axis, value);
            }
            seen.extend(t.frame());
        }
        for step in 1..=10 {
            for (slot, (x, y)) in starts.iter().enumerate() {
                t.change(A::ABS_MT_SLOT, slot as i32);
                t.change(A::ABS_MT_POSITION_X, x * 10 + by.0 * step);
                t.change(A::ABS_MT_POSITION_Y, y * 10 + by.1 * step);
            }
            seen.extend(t.frame());
        }
        for slot in 0..starts.len() {
            t.change(A::ABS_MT_SLOT, slot as i32);
            t.change(A::ABS_MT_TRACKING_ID, -1);
            seen.extend(t.frame());
        }
        seen
    }

    #[test]
    fn recognises_gestures() {
        use Gesture as G;
        let three = [(30, 50), (50, 50), (70, 50)];
        assert_eq!(swipe(&three, (2, -30)), [Touch::Did(G::Home), Touch::Lifted]);
        assert_eq!(swipe(&three, (0, 15)), [Touch::Lifted]);
        assert_eq!(swipe(&three, (30, -15)), [Touch::Lifted]);
        assert_eq!(swipe(&[(5, 10), (25, 10)], (0, 30)), [Touch::Did(G::Notifications)]);
        assert_eq!(swipe(&[(105, 10), (85, 10)], (0, 30)), [Touch::Did(G::QuickPanel)]);
        assert_eq!(swipe(&[(40, 10), (60, 10)], (0, 30)), []);
        assert_eq!(swipe(&[(5, 50), (25, 50)], (0, -30)), []);
        assert_eq!(swipe(&[(5, 10)], (0, 30)), []);
    }
}
