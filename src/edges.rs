//! Notices the pointer being pushed against a screen edge, and takes over the
//! keyboard, mouse and touchpad from there. Uses the desktop's input capture
//! portal, so it needs no access to the devices themselves.

use std::collections::BTreeSet;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use ashpd::desktop::input_capture::{
    Activated, ActivatedBarrier, Barrier, BarrierID, BarrierPosition, Capabilities, CreateSession2Options,
    CreateSessionOptions, InputCapture, Region, ReleaseOptions, StartOptions,
};
use ashpd::desktop::{PersistMode, Session};
use evdev::KeyCode;
use futures::StreamExt;
use reis::ei;
use reis::event::{Connection, DeviceCapability, EiEvent};
use reis::tokio::EiConvertEventStream;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tracing::{debug, warn};

use crate::config;
use crate::control::Side;
use crate::input::{Input, Kind};
use crate::touchpad::{self, Gesture, Touch};

/// How far from the edge the pointer lands when it only touched it.
pub const NEAR: f64 = 12.0;
/// The same after using a device, to leave room for moving on.
pub const FAR: f64 = 120.0;

/// What to tell a running `Edges`.
pub enum Ask {
    /// Give input back, with the pointer this far from the edge.
    Release(f64),
    /// Watch these sides, and no others.
    Watch(BTreeSet<Side>),
}

pub struct Edges {
    portal: InputCapture,
    session: Session<InputCapture>,
    context: ei::Context,
    _connection: Connection,
    events: EiConvertEventStream,
}

/// An ongoing capture: its number and where the pointer comes back.
struct Capture {
    id: Option<u32>,
    left: Option<(Side, (f32, f32))>,
}

/// Asks once whether galaxy-control may do this. The desktop then remembers it,
/// if it is new enough.
async fn permission(portal: &InputCapture) -> Result<Session<InputCapture>> {
    let capabilities = Capabilities::KEYBOARD | Capabilities::POINTER;
    if portal.version() < 2 {
        let options = CreateSessionOptions::default().set_capabilities(capabilities);
        return Ok(portal.create_session(None, options).await?.0);
    }
    let file: PathBuf = config::try_config_dir()?.join("screen-edges-permission");
    let session = portal.create_session2(CreateSession2Options::default()).await?;
    let options = StartOptions::default()
        .set_capabilities(capabilities)
        .set_persist_mode(PersistMode::ExplicitlyRevoked)
        .set_restore_token(std::fs::read_to_string(&file).ok());
    let response = portal.start(&session, None, options).await?.response()?;
    if let Some(token) = response.restore_token() {
        let saved =
            std::fs::create_dir_all(file.parent().expect("has a folder")).and_then(|()| std::fs::write(&file, token));
        if let Err(error) = saved {
            warn!("could not remember the permission: {error}");
        }
    }
    Ok(session)
}

/// The line along one side of a screen.
fn line(side: Side, screen: Region) -> BarrierPosition {
    let (left, top) = (screen.x_offset(), screen.y_offset());
    let (right, bottom) = (left + screen.width() as i32, top + screen.height() as i32);
    match side {
        Side::Left => BarrierPosition::new(left, top, left, bottom - 1),
        Side::Right => BarrierPosition::new(right, top, right, bottom - 1),
        Side::Above => BarrierPosition::new(left, top, right - 1, top),
        Side::Below => BarrierPosition::new(left, bottom, right - 1, bottom),
    }
}

/// Where the pointer comes back after leaving at `at`.
fn inside(side: Side, at: (f32, f32), inset: f64) -> (f64, f64) {
    let (x, y) = (f64::from(at.0), f64::from(at.1));
    match side {
        Side::Left => (x + inset, y),
        Side::Right => (x - inset, y),
        Side::Above => (x, y + inset),
        Side::Below => (x, y - inset),
    }
}

impl Edges {
    /// Asks the desktop for permission and prepares to watch edges.
    pub async fn open() -> Result<Self> {
        let portal = InputCapture::new().await.context("the desktop cannot share its screen edges")?;
        let session = permission(&portal).await.context("the desktop did not allow input capture")?;
        let stream = UnixStream::from(portal.connect_to_eis(&session, Default::default()).await?);
        stream.set_nonblocking(true)?;
        let context = ei::Context::new(stream)?;
        let (connection, events) = context
            .handshake_tokio("galaxy-control", ei::handshake::ContextType::Receiver)
            .await
            .map_err(|error| anyhow!("start receiving input: {error}"))?;
        Ok(Self { portal, session, context, _connection: connection, events })
    }

    /// Places a barrier on each outer edge. The index of a barrier's side is its number minus one.
    async fn guard(&self, watched: &BTreeSet<Side>) -> Result<Vec<Side>> {
        if watched.is_empty() {
            return Ok(Vec::new());
        }
        let zones = self.portal.zones(&self.session, Default::default()).await?.response()?;
        let mut sides = Vec::new();
        let mut barriers = Vec::new();
        for side in watched {
            for screen in zones.regions() {
                sides.push(*side);
                let id = BarrierID::new(sides.len() as u32).expect("not zero");
                barriers.push(Barrier::new(id, line(*side, *screen)));
            }
        }
        let request =
            self.portal.set_pointer_barriers(&self.session, &barriers, zones.zone_set(), Default::default()).await?;
        let response = request.response()?;
        // Edges between two screens are refused, which is what we want.
        debug!("{} screen edges, {} refused", barriers.len(), response.failed_barriers().len());
        if response.failed_barriers().len() == barriers.len() {
            bail!("the desktop accepted none of the screen edges");
        }
        self.portal.enable(&self.session, Default::default()).await?;
        Ok(sides)
    }

    /// Sends `Kind::Edge` when the pointer reaches an edge, then all input until
    /// `asks` tells to give it back, or `Kind::Freed` if the desktop ends it.
    /// Fingers on a touchpad scroll `scroll_speed` times as far as usual.
    pub async fn run(
        mut self,
        tx: mpsc::Sender<Input>,
        mut asks: mpsc::UnboundedReceiver<Ask>,
        scroll_speed: f32,
    ) -> Result<()> {
        let portal = &self.portal;
        let mut watched = BTreeSet::new();
        let mut activated = pin!(portal.receive_activated().await?);
        let mut deactivated = pin!(portal.receive_deactivated().await?);
        let mut disabled = pin!(portal.receive_disabled().await?);
        let mut zones_changed = pin!(portal.receive_zones_changed().await?);
        let mut barriers = self.guard(&watched).await?;
        let mut capture: Option<Capture> = None;
        let mut changed = false;
        let mut fraction = Fraction::default();
        let mut swipe = Swipe::new(natural_scrolling());
        let mut steps = Steps::new(scroll_speed);
        let at_side = Arc::new(AtomicBool::new(false));
        let (touches, mut touched) = mpsc::unbounded_channel();
        let mut touchpads = JoinSet::new();
        touchpads.spawn(touchpad::watch(touches, at_side.clone()));
        let mut overview = false;
        let send = async |kind| tx.send(Input { device: 0, kind }).await;
        loop {
            tokio::select! {
                Some(event) = activated.next() => {
                    let (side, started) = begin(&event, &barriers);
                    capture = Some(started);
                    fraction = Fraction::default();
                    match side {
                        Some(side) => send(Kind::Edge(side)).await?,
                        None => self.end(&mut capture, NEAR).await,
                    }
                }
                Some(ask) = asks.recv() => match ask {
                    Ask::Release(inset) => self.end(&mut capture, inset).await,
                    Ask::Watch(sides) => {
                        changed |= sides != watched;
                        watched = sides;
                    }
                },
                Some(touch) = touched.recv(), if capture.is_some() || overview || !touched.is_empty() => match touch {
                    Touch::Did(gesture) if capture.is_some() => {
                        overview = gesture == Gesture::Home;
                        send(Kind::Gesture(gesture)).await?;
                    }
                    // GNOME followed the same fingers.
                    Touch::Lifted if std::mem::take(&mut overview) => close_overview(),
                    _ => {}
                },
                // Changing the edges would end a capture, so it waits for that.
                () = std::future::ready(()), if changed && capture.is_none() => {
                    changed = false;
                    if !barriers.is_empty() {
                        self.portal.disable(&self.session, Default::default()).await?;
                    }
                    barriers = self.guard(&watched).await?;
                }
                Some(event) = deactivated.next() => {
                    let ours = capture.as_ref().is_some_and(|c| c.id == event.activation_id());
                    if ours {
                        capture = None;
                        send(Kind::Freed).await?;
                    }
                }
                Some(_) = disabled.next() => {
                    if capture.take().is_some() {
                        send(Kind::Freed).await?;
                    }
                    barriers = self.guard(&watched).await?;
                }
                Some(_) = zones_changed.next() => {
                    debug!("the screens changed");
                    if capture.take().is_some() {
                        send(Kind::Freed).await?;
                    }
                    self.portal.disable(&self.session, Default::default()).await?;
                    barriers = self.guard(&watched).await?;
                }
                event = self.events.next() => {
                    let event = event.context("the desktop stopped sending input")?.map_err(|e| anyhow!("{e}"))?;
                    match event {
                        EiEvent::Disconnected(_) => bail!("the desktop stopped sending input"),
                        EiEvent::SeatAdded(added) => {
                            added.seat.bind_capabilities(
                                DeviceCapability::Pointer
                                    | DeviceCapability::Keyboard
                                    | DeviceCapability::Scroll
                                    | DeviceCapability::Button,
                            );
                            self.context.flush()?;
                        }
                        EiEvent::ScrollStop(_) | EiEvent::ScrollCancel(_) => {
                            swipe.stop();
                            steps.stop();
                        }
                        EiEvent::ScrollDelta(scroll) if capture.is_some() => {
                            match swipe.scroll(scroll.dx, scroll.dy, at_side.load(Ordering::Relaxed), Instant::now()) {
                                Some(Scrolled::By(y)) => {
                                    if let Some(kind) = steps.scroll(y) {
                                        send(kind).await?;
                                    }
                                }
                                Some(Scrolled::Back) => {
                                    debug!("swiped back");
                                    send(Kind::Key(KeyCode::KEY_BACK, 1)).await?;
                                    send(Kind::Key(KeyCode::KEY_BACK, 0)).await?;
                                }
                                Some(Scrolled::Split) => send(Kind::Gesture(Gesture::SplitScreen)).await?,
                                None => {}
                            }
                        }
                        event if capture.is_some() => {
                            if let Some(kind) = fraction.convert(&event) {
                                send(kind).await?;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    async fn end(&self, capture: &mut Option<Capture>, inset: f64) {
        let Some(capture) = capture.take() else { return };
        let back = capture.left.map(|(side, at)| inside(side, at, inset));
        let options = ReleaseOptions::default().set_activation_id(capture.id).set_cursor_position(back);
        if let Err(error) = self.portal.release(&self.session, options).await {
            debug!("release: {error}");
        }
    }
}

fn begin(event: &Activated, barriers: &[Side]) -> (Option<Side>, Capture) {
    let side = match event.barrier_id() {
        Some(ActivatedBarrier::Barrier(id)) => barriers.get(id.get() as usize - 1).copied(),
        _ => None,
    };
    (side, Capture { id: event.activation_id(), left: side.zip(event.cursor_position()) })
}

/// Turns the desktop's fractional movement into whole steps without losing any.
#[derive(Default)]
struct Fraction {
    movement: (f32, f32),
}

impl Fraction {
    fn convert(&mut self, event: &EiEvent) -> Option<Kind> {
        Some(match event {
            EiEvent::PointerMotion(motion) => {
                let (x, y) = whole(&mut self.movement, motion.dx, motion.dy)?;
                Kind::Move(x, y)
            }
            EiEvent::Button(button) => key(button.button, button.state == ei::button::ButtonState::Press),
            EiEvent::KeyboardKey(event) => key(event.key, event.state == ei::keyboard::KeyState::Press),
            EiEvent::ScrollDiscrete(scroll) => Kind::Wheel(scroll.discrete_dx, -scroll.discrete_dy),
            _ => return None,
        })
    }
}

/// How far fingers scroll on this PC for one wheel step on the device. Android moves
/// 64 of its own units per step, so this is a little faster than on the PC.
const STEP: f32 = 40.0;

/// Turns fine scrolling with fingers into wheel steps, which is all that devices take.
/// Each step is a jump there, so they go out one at a time instead of in bursts.
struct Steps {
    length: f32,
    /// Scrolled but not sent, down is positive.
    rest: f32,
    /// Which way it went last, 0 when fingers have not scrolled yet.
    way: f32,
}

impl Steps {
    fn new(speed: f32) -> Self {
        Self { length: STEP / speed, rest: 0.0, way: 0.0 }
    }

    fn scroll(&mut self, dy: f32) -> Option<Kind> {
        if dy != 0.0 && self.way != dy.signum() {
            self.way = dy.signum();
            // Starting and turning around need only half the way, to answer soon.
            self.rest = self.way * self.length / 2.0;
        }
        self.rest += dy;
        if self.rest.abs() < self.length {
            return None;
        }
        let down = self.rest.signum();
        // What a very fast swipe leaves over must not keep scrolling for long.
        self.rest = down * (self.rest.abs() - self.length).min(2.0 * self.length);
        Some(Kind::Wheel(0, -120 * down as i32))
    }

    fn stop(&mut self) {
        (self.rest, self.way) = (0.0, 0.0);
    }
}

/// Closes GNOME's overview, which opens on this PC when three fingers move up.
fn close_overview() {
    tokio::spawn(async {
        let arguments = ["call", "--session", "--dest", "org.gnome.Shell", "--object-path", "/org/gnome/Shell"];
        let result = tokio::process::Command::new("gdbus")
            .args(arguments)
            .args(["--method", "org.freedesktop.DBus.Properties.Set", "org.gnome.Shell", "OverviewActive", "<false>"])
            .output()
            .await;
        if !result.as_ref().is_ok_and(|output| output.status.success()) {
            debug!("could not close the overview: {result:?}");
        }
    });
}

/// How far two fingers move before the direction is settled.
const SETTLE: f32 = 8.0;
/// How far they move sideways to go back.
const SWIPE: f32 = 80.0;
/// A pause this long starts a new gesture, if the desktop did not tell of its end.
const PAUSE: Duration = Duration::from_millis(400);

/// Whether the fingers move the content rather than the scrollbar.
fn natural_scrolling() -> bool {
    let arguments = ["get", "org.gnome.desktop.peripherals.touchpad", "natural-scroll"];
    let output = std::process::Command::new("gsettings").args(arguments).output();
    !output.is_ok_and(|o| o.stdout.starts_with(b"false"))
}

#[derive(Debug, PartialEq)]
enum Scrolled {
    By(f32),
    Back,
    Split,
}

#[derive(Clone, Copy)]
enum Direction {
    Vertical,
    /// Down from a side of the touchpad, which `touchpad` handles.
    Side,
    /// With whether it already went far enough.
    LeftToRight(bool),
    RightToLeft(bool),
}

/// Tells two-finger swipes to the side, which mean "back" and "split screen",
/// from scrolling. A gesture keeps the direction it started with.
struct Swipe {
    /// 1 when moving the fingers to the right scrolls to the right, and the same for down.
    sign: f32,
    moved: (f32, f32),
    direction: Option<Direction>,
    last: Option<Instant>,
}

impl Swipe {
    fn new(natural: bool) -> Self {
        Self { sign: if natural { -1.0 } else { 1.0 }, moved: (0.0, 0.0), direction: None, last: None }
    }

    fn stop(&mut self) {
        self.moved = (0.0, 0.0);
        self.direction = None;
    }

    fn scroll(&mut self, dx: f32, dy: f32, at_side: bool, now: Instant) -> Option<Scrolled> {
        if self.last.replace(now).is_some_and(|last| now - last > PAUSE) {
            self.stop();
        }
        self.moved.0 += dx;
        self.moved.1 += dy;
        let (x, y) = self.moved;
        match &mut self.direction {
            None if x.abs() + y.abs() < SETTLE => None,
            None => {
                let direction = match x * self.sign {
                    _ if x.abs() < 1.5 * y.abs() && at_side && y * self.sign > 0.0 => Direction::Side,
                    _ if x.abs() < 1.5 * y.abs() => Direction::Vertical,
                    right if right > 0.0 => Direction::LeftToRight(false),
                    _ => Direction::RightToLeft(false),
                };
                self.direction = Some(direction);
                match direction {
                    Direction::Vertical => Some(Scrolled::By(y)),
                    _ => None,
                }
            }
            Some(Direction::Vertical) => Some(Scrolled::By(dy)),
            Some(Direction::Side) => None,
            Some(Direction::LeftToRight(done)) => {
                let now = !*done && x * self.sign >= SWIPE;
                *done |= now;
                now.then_some(Scrolled::Back)
            }
            Some(Direction::RightToLeft(done)) => {
                let now = !*done && -x * self.sign >= SWIPE;
                *done |= now;
                now.then_some(Scrolled::Split)
            }
        }
    }
}

fn key(code: u32, down: bool) -> Kind {
    Kind::Key(KeyCode(code as u16), i32::from(down))
}

fn whole(rest: &mut (f32, f32), x: f32, y: f32) -> Option<(i32, i32)> {
    rest.0 += x;
    rest.1 += y;
    let steps = (rest.0.trunc(), rest.1.trunc());
    rest.0 -= steps.0;
    rest.1 -= steps.1;
    (steps != (0.0, 0.0)).then_some((steps.0 as i32, steps.1 as i32))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_fractions() {
        let mut rest = (0.0, 0.0);
        assert_eq!(whole(&mut rest, 0.5, -0.25), None);
        assert_eq!(whole(&mut rest, 0.75, -1.0), Some((1, -1)));
        assert_eq!(rest, (0.25, -0.25));
    }

    #[test]
    fn comes_back_inside_the_screen() {
        assert_eq!(inside(Side::Right, (1920.0, 300.0), NEAR), (1908.0, 300.0));
        assert_eq!(inside(Side::Above, (5.0, 0.0), FAR), (5.0, 120.0));
    }

    fn swipe(natural: bool, at_side: bool, step: (f32, f32)) -> Vec<Scrolled> {
        let (mut swipe, start) = (Swipe::new(natural), Instant::now());
        (0..30).filter_map(|i| swipe.scroll(step.0, step.1, at_side, start + Duration::from_millis(i * 8))).collect()
    }

    #[test]
    fn swiping_right_goes_back_once() {
        assert_eq!(swipe(true, false, (-5.0, 0.5)), [Scrolled::Back]);
        assert_eq!(swipe(false, false, (5.0, 0.5)), [Scrolled::Back]);
    }

    #[test]
    fn swiping_left_splits_the_screen_once() {
        assert_eq!(swipe(true, false, (5.0, 0.5)), [Scrolled::Split]);
        assert_eq!(swipe(false, true, (-5.0, 0.5)), [Scrolled::Split]);
    }

    #[test]
    fn up_and_down_scroll_without_losing_anything() {
        let total = |all: Vec<Scrolled>| {
            all.iter().fold(0.0, |sum, s| match s {
                Scrolled::By(y) => sum + y,
                other => panic!("not {other:?}"),
            })
        };
        assert_eq!(total(swipe(true, false, (-1.0, 5.0))), 150.0, "a slanted scroll stays vertical");
        assert_eq!(total(swipe(true, false, (0.0, -5.0))), -150.0);
        assert_eq!(total(swipe(true, true, (0.0, 5.0))), 150.0, "up from a side still scrolls");
        assert!(swipe(true, true, (0.0, -5.0)).is_empty(), "down from a side is a gesture");
    }

    #[test]
    fn fingers_scroll_in_even_steps() {
        let scroll = |steps: &mut Steps, dy: f32, times: usize| -> Vec<i32> {
            (0..times)
                .map(|_| match steps.scroll(dy) {
                    Some(Kind::Wheel(0, y)) => y,
                    _ => 0,
                })
                .collect()
        };
        let mut steps = Steps::new(1.0);
        assert_eq!(scroll(&mut steps, 10.0, 10), [0, -120, 0, 0, 0, -120, 0, 0, 0, -120]);
        assert_eq!(scroll(&mut steps, -10.0, 2), [0, 120], "turning around answers at once");
        steps.stop();
        assert_eq!(scroll(&mut steps, 1000.0, 1), [-120], "one at a time");
        assert_eq!(scroll(&mut steps, 1.0, 5), [-120, -120, 0, 0, 0], "and no long tail");
        assert_eq!(scroll(&mut Steps::new(2.0), 10.0, 4), [-120, 0, -120, 0]);
    }

    #[test]
    fn each_swipe_counts() {
        let (mut swipe, now) = (Swipe::new(true), Instant::now());
        for _ in 0..2 {
            assert_eq!(swipe.scroll(-50.0, 0.0, false, now), None);
            assert_eq!(swipe.scroll(-50.0, 0.0, false, now), Some(Scrolled::Back));
            swipe.stop();
        }
        assert_eq!(swipe.scroll(-50.0, 0.0, false, now), None);
        assert_eq!(swipe.scroll(-50.0, 0.0, false, now + Duration::from_secs(1)), None, "a pause starts over");
    }
}
