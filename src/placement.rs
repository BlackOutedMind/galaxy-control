//! Which side each phone or tablet is on, learned from where the pointer is pushed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::control::Side;

/// How far to push past an edge before anything switches.
pub const PUSH: f32 = 30.0;

/// How far to push past the edge of a device to come back.
const PUSH_BACK: f32 = 100.0;
/// The most a hand moves across the widest screen, a tablet's.
const WIDEST: f32 = 1800.0;

#[derive(Default, Serialize, Deserialize)]
struct Arrangement {
    /// Names of devices, the most important one first.
    #[serde(default)]
    order: Vec<String>,
    #[serde(default)]
    sides: BTreeMap<String, Side>,
}

/// Which devices come first and the side each is on, kept between runs.
pub struct Placement {
    arrangement: Arrangement,
    file: Option<PathBuf>,
    /// When the file was last written, to notice changes by `arrange`.
    written: Option<SystemTime>,
}

fn read(file: &Path) -> Option<Arrangement> {
    let text = std::fs::read(file).ok()?;
    // Earlier versions only kept the sides.
    match serde_json::from_slice(&text) {
        Ok(sides) => Some(Arrangement { order: Vec::new(), sides }),
        Err(_) => serde_json::from_slice(&text).ok(),
    }
}

fn written(file: Option<&PathBuf>) -> Option<SystemTime> {
    std::fs::metadata(file?).ok()?.modified().ok()
}

impl Placement {
    pub fn load(file: Option<PathBuf>) -> Self {
        let arrangement = file.as_deref().and_then(read).unwrap_or_default();
        Self { arrangement, written: written(file.as_ref()), file }
    }

    /// Reads the file again if something else changed it. Returns whether it did.
    pub fn refresh(&mut self) -> bool {
        let now = written(self.file.as_ref());
        if now.is_none() || now == self.written {
            return false;
        }
        self.written = now;
        let Some(arrangement) = self.file.as_deref().and_then(read) else { return false };
        self.arrangement = arrangement;
        true
    }

    pub fn side(&self, name: &str) -> Option<Side> {
        self.arrangement.sides.get(name).copied()
    }

    /// Sorts devices: lower comes first. Without an order, tablets do.
    pub fn rank(&self, name: &str) -> usize {
        let order = &self.arrangement.order;
        let tablet = name.to_lowercase().contains("tab");
        order.iter().position(|n| n == name).unwrap_or(order.len() + usize::from(!tablet))
    }

    /// Which side to assume for a device that has none yet.
    pub fn guess(&self, name: &str) -> Side {
        let taken = |side| self.arrangement.sides.values().any(|s| *s == side);
        self.side(name).unwrap_or(if taken(Side::Right) && !taken(Side::Left) { Side::Left } else { Side::Right })
    }

    /// Picks the device that a push against `side` means. `ready` holds the
    /// connected devices, the most important one first.
    pub fn choose<'a>(&self, side: Side, ready: &[&'a str]) -> Option<&'a str> {
        let find = |wanted: &dyn Fn(&str) -> bool| ready.iter().copied().find(|name| wanted(name));
        find(&|name| self.side(name) == Some(side)).or_else(|| find(&|name| self.side(name).is_none()))
    }

    /// The edges that lead to one of the `ready` devices. One without a side may
    /// be at any side edge that is free.
    pub fn edges(&self, ready: &[&str]) -> BTreeSet<Side> {
        let mut edges: BTreeSet<Side> = ready.iter().filter_map(|name| self.side(name)).collect();
        if ready.iter().any(|name| self.side(name).is_none()) {
            edges.extend([Side::Left, Side::Right]);
        }
        edges
    }

    /// Sets the order and sides at once. A device without a side is placed by
    /// the first push again.
    pub fn arrange(&mut self, devices: &[(String, Option<Side>)]) {
        self.arrangement.order = devices.iter().map(|(name, _)| name.clone()).collect();
        self.arrangement.sides.clear();
        for (name, side) in devices {
            if let Some(side) = side {
                self.arrangement.sides.retain(|_, s| s != side);
                self.arrangement.sides.insert(name.clone(), *side);
            }
        }
        self.save();
    }

    /// Every device that has an order or a side.
    pub fn names(&self) -> impl Iterator<Item = String> {
        let names: BTreeSet<&String> = self.arrangement.order.iter().chain(self.arrangement.sides.keys()).collect();
        names.into_iter().cloned().collect::<Vec<_>>().into_iter()
    }

    /// Puts a device on a side. Whatever was there has to be placed again.
    pub fn put(&mut self, name: &str, side: Side) {
        if self.side(name) == Some(side) {
            return;
        }
        self.arrangement.sides.retain(|_, s| *s != side);
        self.arrangement.sides.insert(name.to_string(), side);
        self.save();
    }

    /// Gives `next` the place of `current`, and the other way round.
    pub fn swap(&mut self, current: &str, next: &str) {
        let sides = &mut self.arrangement.sides;
        let (a, b) = (sides.remove(current), sides.remove(next));
        sides.extend(a.map(|side| (next.to_string(), side)));
        sides.extend(b.map(|side| (current.to_string(), side)));
        self.save();
    }

    fn save(&mut self) {
        let Some(file) = &self.file else { return };
        let write = || -> anyhow::Result<()> {
            if let Some(folder) = file.parent() {
                std::fs::create_dir_all(folder)?;
            }
            Ok(std::fs::write(file, serde_json::to_vec_pretty(&self.arrangement)?)?)
        };
        if let Err(error) = write() {
            warn!("could not remember where the devices are: {error:#}");
        }
        self.written = written(self.file.as_ref());
    }
}

/// How far `(x, y)` moves away from this PC when the device is on `side`.
pub fn outward(side: Side, x: f32, y: f32) -> f32 {
    match side {
        Side::Left => -x,
        Side::Right => x,
        Side::Above => -y,
        Side::Below => y,
    }
}

/// Movement that puts the device's pointer against the edge facing this PC.
pub fn park(side: Side) -> (i32, i32) {
    const FAR: i32 = 10_000;
    match side {
        Side::Left => (FAR, 0),
        Side::Right => (-FAR, 0),
        Side::Above => (0, FAR),
        Side::Below => (0, -FAR),
    }
}

/// Notices when the pointer is pushed back out of the device's screen.
///
/// Over Bluetooth a device never tells where its pointer is. It follows the hand
/// evenly, though, because `speed` takes out the device's own acceleration. Every
/// visit starts at the edge facing this PC, and every push against that edge
/// corrects what went wrong since.
#[derive(Default)]
pub struct Return {
    /// Distance from the edge facing this PC; negative is a push against it.
    distance: f32,
}

impl Return {
    /// For a pointer that may be at any place on the screen.
    pub fn anywhere() -> Self {
        Self { distance: WIDEST }
    }

    /// For a pointer that was put in the top right corner.
    pub fn top_right(side: Side) -> Self {
        let near = matches!(side, Side::Left | Side::Below);
        Self { distance: if near { 0.0 } else { WIDEST } }
    }

    /// Records movement away from this PC. Returns true once it is time to go back.
    pub fn moved(&mut self, outward: f32) -> bool {
        self.distance = (self.distance + outward).min(WIDEST);
        self.distance <= -PUSH_BACK
    }

    /// Stops a push from counting, for example while something is dragged.
    pub fn stay(&mut self) {
        self.distance = self.distance.max(0.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn placement(sides: &[(&str, Side)]) -> Placement {
        let sides = sides.iter().map(|(n, s)| (n.to_string(), *s)).collect();
        Placement { arrangement: Arrangement { order: Vec::new(), sides }, file: None, written: None }
    }

    #[test]
    fn learns_sides_from_pushes() {
        let mut p = placement(&[]);
        assert_eq!(p.choose(Side::Right, &[]), None);
        assert_eq!(p.choose(Side::Right, &["fold", "tab"]), Some("fold"));
        p.put("fold", Side::Right);
        assert_eq!(p.choose(Side::Right, &["tab", "fold"]), Some("fold"));
        assert_eq!(p.choose(Side::Left, &["fold", "tab"]), Some("tab"), "a free edge means the one without a side");
        p.put("tab", Side::Left);
        assert_eq!(p.choose(Side::Above, &["fold", "tab"]), None);
        assert_eq!(p.choose(Side::Left, &["fold"]), None, "the wrong edge does nothing, even if it is the only one");
        assert_eq!(p.edges(&["fold"]), [Side::Right].into());
        assert_eq!(p.edges(&["fold", "new"]), [Side::Left, Side::Right].into());
        assert_eq!(p.edges(&[]), [].into());
        p.put("fold", Side::Left);
        assert_eq!((p.side("fold"), p.side("tab")), (Some(Side::Left), None));
    }

    #[test]
    fn swaps_a_wrong_guess() {
        let mut p = placement(&[("fold", Side::Right)]);
        p.swap("fold", "tab");
        assert_eq!((p.side("fold"), p.side("tab")), (None, Some(Side::Right)));
        p.put("fold", Side::Left);
        p.swap("tab", "fold");
        assert_eq!((p.side("fold"), p.side("tab")), (Some(Side::Right), Some(Side::Left)));
    }

    #[test]
    fn important_devices_come_first() {
        let mut p = placement(&[]);
        assert!(p.rank("Galaxy Tab S10 FE") < p.rank("Z Fold7"), "tablets come first unless told otherwise");
        p.arrange(&[("Z Fold7".into(), None), ("Galaxy Tab S10 FE".into(), Some(Side::Left))]);
        assert!(p.rank("Z Fold7") < p.rank("Galaxy Tab S10 FE"));
        assert_eq!((p.side("Z Fold7"), p.guess("Z Fold7")), (None, Side::Right));
    }

    #[test]
    fn reads_the_old_format_and_later_changes() {
        let folder = std::env::temp_dir().join(format!("galaxy-control-arrange-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("sides.json");
        std::fs::write(&file, r#"{"Tab": "left"}"#).unwrap();
        let mut running = Placement::load(Some(file.clone()));
        assert_eq!(running.side("Tab"), Some(Side::Left));
        assert!(!running.refresh());
        std::thread::sleep(std::time::Duration::from_millis(20));
        Placement::load(Some(file)).arrange(&[("Tab".into(), Some(Side::Above))]);
        assert!(running.refresh() && running.side("Tab") == Some(Side::Above));
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn remembers_sides() {
        let folder = std::env::temp_dir().join(format!("galaxy-control-test-{}", std::process::id()));
        let file = Some(folder.join("sides.json"));
        Placement::load(file.clone()).put("Tab S10 FE", Side::Left);
        assert_eq!(Placement::load(file).side("Tab S10 FE"), Some(Side::Left));
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn returns_after_a_push_as_long_as_the_way_out() {
        let mut r = Return::default();
        assert!(!r.moved(600.0));
        assert!(!r.moved(-600.0), "only just at the edge");
        assert!(!r.moved(20.0 - PUSH_BACK));
        assert!(r.moved(-20.0));
        let mut r = Return::anywhere();
        assert!(!r.moved(1e6));
        assert!(r.moved(-WIDEST - PUSH_BACK), "screens have an end");
        let mut r = Return::default();
        assert!(!r.moved(20.0 - PUSH_BACK));
        r.stay();
        assert!(!r.moved(20.0 - PUSH_BACK), "dragging does not count");
    }
}
