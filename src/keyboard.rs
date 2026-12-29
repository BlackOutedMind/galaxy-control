//! Makes this PC a standard Bluetooth LE keyboard and mouse, through BlueZ.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use bluer::adv::{Advertisement, AdvertisementHandle};
use bluer::agent::{Agent, AgentHandle, ReqError};
use bluer::gatt::CharacteristicWriter;
use bluer::gatt::local::{
    Application, ApplicationHandle, Characteristic, CharacteristicControl, CharacteristicControlEvent,
    CharacteristicNotify, CharacteristicNotifyMethod, CharacteristicRead, CharacteristicWrite,
    CharacteristicWriteMethod, Descriptor, DescriptorRead, Service, characteristic_control,
};
use bluer::{Adapter, Address, Uuid, UuidExt};
use futures::stream::{SelectAll, StreamExt, select_all};
use futures::{FutureExt, stream::BoxStream};
use tokio::sync::{Mutex, mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tracing::{debug, info, warn};

use crate::bluetooth;
use crate::connect::Event;
use crate::control::{Action, Control, Side, motion};
use crate::edges::{Ask, FAR, NEAR};
use crate::feature::Feature;
use crate::hid::{REPORT_MAP, REPORTS, Report, State};
use crate::input::{Held, Input, Kind, Pacer};
use crate::placement::{PUSH, Placement, Return, outward, park};
use crate::remote::{Command, Ready, Remote, Status};
use crate::speed::Speed;
use crate::touchpad::Gesture;
use crate::trace::Trace;

const HID_SERVICE: u16 = 0x1812;
const HID_INFORMATION: u16 = 0x2a4a;
const HID_REPORT_MAP: u16 = 0x2a4b;
const HID_CONTROL_POINT: u16 = 0x2a4c;
const HID_REPORT: u16 = 0x2a4d;
const REPORT_REFERENCE: u16 = 0x2908;
const KEYBOARD_APPEARANCE: u16 = 0x03c1;

/// How long a connected phone may take to ask for input before we prompt it.
const GRACE: Duration = Duration::from_secs(5);

/// How long a push past an edge may pause. Resting there is not a push.
const PUSH_TIME: Duration = Duration::from_millis(500);

/// How long the edges do nothing after coming back, so that the same movement
/// does not lead straight to the device again.
const REST: Duration = Duration::from_millis(600);
/// Edges keep resting until nobody has pushed against them for this long.
const REST_PUSHED: Duration = Duration::from_millis(250);

/// How far a push may waver.
const SLACK: f32 = 8.0;

/// How long the pointer stands still after it was put at the edge. Android
/// would otherwise take what follows for part of that very fast movement.
const SETTLE: Duration = Duration::from_millis(60);

/// Samsung waits this many milliseconds at most between movements, to even out
/// their arrival. With the real time between them, movement held up by Wi-Fi would
/// be played back about as fast as more arrives, so the pointer would trail behind.
const CATCH_UP: u8 = 2;

/// How long a device needs to take in a new arrangement.
const ARRANGE: Duration = Duration::from_millis(300);

/// Time between the parts of a gesture, so that Android sees each of them.
const STEP: Duration = Duration::from_millis(16);
/// What Android calls NOTIFICATION, by its Linux number.
const NOTIFICATIONS: u16 = 204;
/// The movement that pulls down the quick panel.
const PULL: usize = 24;
const PULL_STEP: i32 = 25;
/// How far from the corner it starts, so that the pointer does not leave by accident.
const CORNER: i32 = 60;

/// Takes input away from this PC, and gives it back.
pub enum Capture {
    /// Holds back the devices themselves.
    Devices(watch::Sender<bool>),
    /// Tells the desktop to take input back. It hands it over at the edges.
    Edges(mpsc::UnboundedSender<Ask>),
}

impl Capture {
    fn take(&self) {
        if let Self::Devices(grab) = self {
            grab.send_replace(true);
        }
    }

    fn give_back(&self, inset: f64) {
        match self {
            Self::Devices(grab) => {
                grab.send_replace(false);
            }
            Self::Edges(release) => {
                let _ = release.send(Ask::Release(inset));
            }
        }
    }
}

/// The key combinations, and where each device is.
pub struct Controls {
    pub capture: Capture,
    /// Switches to the next device and back, or only back when edges are used.
    pub toggle: Held,
    /// With edges, corrects a wrong guess by going to the other device.
    pub next: Held,
    /// With edges, put the device in use on a side.
    pub sides: Vec<(Held, Side)>,
    pub placement: Placement,
    /// How fast the pointer is on devices, 1 being like on this PC.
    pub pointer_speed: f32,
    /// What devices take for one wheel step over the network.
    pub wheel_step: i32,
    /// Another program that follows and steers.
    pub remote: Remote,
}

/// The part of this PC that is a Bluetooth keyboard.
pub struct Offer<'a> {
    pub adapter: &'a str,
    /// Whether new devices may pair.
    pub pairing: bool,
}

/// How devices are reached over the network.
pub struct Network {
    /// Devices known by the Samsung account.
    pub names: BTreeMap<Address, String>,
    /// Size of this PC's screen.
    pub screen: (u32, u32),
    /// Tells which devices could move.
    pub wanted: mpsc::UnboundedSender<Event>,
    /// The connections made for them.
    pub features: mpsc::UnboundedReceiver<(Address, Feature)>,
}

/// A device's connection over the network. The Bluetooth keyboard stays as a fallback.
struct Fast {
    feature: Feature,
    control: Control,
    /// Set once the device told about its screen.
    ready: bool,
    _reader: JoinSet<()>,
}

fn uuid(short: u16) -> Uuid {
    Uuid::from_u16(short)
}

fn fixed(short: u16, value: &'static [u8]) -> Characteristic {
    Characteristic {
        uuid: uuid(short),
        read: Some(CharacteristicRead {
            read: true,
            encrypt_read: true,
            fun: Box::new(move |request| {
                async move { Ok(value.get(usize::from(request.offset)..).unwrap_or_default().to_vec()) }.boxed()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// An input report the phone subscribes to.
fn report(id: u8) -> (Characteristic, CharacteristicControl) {
    const EMPTY: [&[u8]; REPORTS] = [&[0; 8], &[0; 7], &[0; 2]];
    let (control, control_handle) = characteristic_control();
    let mut characteristic = fixed(HID_REPORT, EMPTY[usize::from(id) - 1]);
    characteristic.notify =
        Some(CharacteristicNotify { notify: true, method: CharacteristicNotifyMethod::Io, ..Default::default() });
    characteristic.control_handle = control_handle;
    characteristic.descriptors = vec![Descriptor {
        uuid: uuid(REPORT_REFERENCE),
        read: Some(DescriptorRead {
            read: true,
            encrypt_read: true,
            // The report's ID, and 1 for "input".
            fun: Box::new(move |_| async move { Ok(vec![id, 1]) }.boxed()),
            ..Default::default()
        }),
        ..Default::default()
    }];
    (characteristic, control)
}

type Subscriptions = SelectAll<BoxStream<'static, (usize, CharacteristicControlEvent)>>;

async fn publish(adapter: &Adapter) -> Result<Published> {
    let mut characteristics = vec![
        // HID 1.11, no country, may wake the phone and reconnects by itself.
        fixed(HID_INFORMATION, &[0x11, 0x01, 0x00, 0x03]),
        fixed(HID_REPORT_MAP, REPORT_MAP),
        Characteristic {
            uuid: uuid(HID_CONTROL_POINT),
            write: Some(CharacteristicWrite {
                write_without_response: true,
                method: CharacteristicWriteMethod::Fun(Box::new(|_, _| async { Ok(()) }.boxed())),
                ..Default::default()
            }),
            ..Default::default()
        },
    ];
    let mut streams = Vec::new();
    for index in 0..REPORTS {
        let (characteristic, control) = report(index as u8 + 1);
        characteristics.push(characteristic);
        streams.push(control.map(move |event| (index, event)).boxed());
    }
    let service = Service { uuid: uuid(HID_SERVICE), primary: true, characteristics, ..Default::default() };
    let application = Application { services: vec![service], ..Default::default() };
    let handle = adapter.serve_gatt_application(application).await.context("offer the Bluetooth keyboard")?;
    Ok((handle, select_all(streams)))
}

async fn advertise(adapter: &Adapter, pairing: bool) -> Result<AdvertisementHandle> {
    let advertisement = Advertisement {
        service_uuids: BTreeSet::from([uuid(HID_SERVICE)]),
        appearance: Some(KEYBOARD_APPEARANCE),
        local_name: Some(adapter.alias().await?),
        discoverable: Some(pairing),
        ..Default::default()
    };
    adapter.advertise(advertisement).await.context("announce the Bluetooth keyboard")
}

/// Asks in the terminal before a new device may pair.
async fn pairing_agent(session: &bluer::Session) -> Result<AgentHandle> {
    // A plain thread, because a waiting read in tokio would hold up exiting.
    let (tx, lines) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let lines = Arc::new(Mutex::new(lines));
    let agent = Agent {
        request_default: true,
        request_confirmation: Some(Box::new(move |request| {
            let lines = lines.clone();
            async move {
                let mut lines = lines.lock().await;
                while lines.try_recv().is_ok() {}
                eprintln!("\nA device wants to pair. Does it show the code {:06}? [y/N]", request.passkey);
                match timeout(Duration::from_secs(25), lines.recv()).await {
                    Ok(Some(answer)) if answer.trim().eq_ignore_ascii_case("y") => {
                        eprintln!("Accepted. Confirm it on the device too.");
                        Ok(())
                    }
                    _ => {
                        eprintln!("Not paired.");
                        Err(ReqError::Rejected)
                    }
                }
            }
            .boxed()
        })),
        ..Default::default()
    };
    session.register_agent(agent).await.context("get ready to pair")
}

struct Phone {
    name: String,
    /// One per report, in report order.
    writers: [Option<CharacteristicWriter>; REPORTS],
}

impl Phone {
    fn ready(&self) -> bool {
        self.writers.iter().all(Option::is_some)
    }

    fn gone(&self) -> bool {
        self.writers.iter().flatten().any(|w| w.is_closed().unwrap_or(true))
    }

    async fn send(&self, reports: Vec<Report>) -> Result<()> {
        for report in reports {
            let writer = self.writers[usize::from(report.id) - 1].as_ref().context("not ready")?;
            timeout(Duration::from_secs(2), writer.send(&report.data)).await.context("no answer")??;
        }
        Ok(())
    }
}

/// Where the keyboard and mouse go.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Target {
    Pc,
    /// Waiting for every key to come up, so that none stays stuck on this PC.
    Waiting(Address),
    /// The pointer is being pushed past an edge, this far by now.
    Pushing {
        address: Address,
        side: Side,
        pushed: f32,
        until: Instant,
    },
    Phone(Address),
}

impl Target {
    fn address(self) -> Option<Address> {
        match self {
            Self::Pc => None,
            Self::Waiting(address) | Self::Pushing { address, .. } | Self::Phone(address) => Some(address),
        }
    }
}

fn towards(side: Side) -> &'static str {
    match side {
        Side::Left => "to the left",
        Side::Right => "to the right",
        Side::Above => "up",
        Side::Below => "down",
    }
}

fn place_of(side: Side) -> &'static str {
    match side {
        Side::Left => "left of this PC",
        Side::Right => "right of this PC",
        Side::Above => "above this PC",
        Side::Below => "below this PC",
    }
}

type Published = (ApplicationHandle, Subscriptions);

/// The next device that asks for input, or nothing without a Bluetooth keyboard.
async fn notified(published: &mut Option<Published>) -> Option<(usize, CharacteristicControlEvent)> {
    match published {
        Some((_, subscriptions)) => subscriptions.next().await,
        None => std::future::pending().await,
    }
}

type Heard = (Address, Result<Vec<u8>>);

struct Keyboard<'a> {
    /// Missing when only the network is used.
    adapter: Option<&'a Adapter>,
    controls: &'a mut Controls,
    /// Set while a device was reached through an edge.
    way_back: Option<(Side, Return)>,
    /// Edges are ignored until then.
    resting: Option<Instant>,
    fast: BTreeMap<Address, Fast>,
    network: Network,
    /// What devices say over the network, or why that ended.
    heard: (mpsc::UnboundedSender<Heard>, mpsc::UnboundedReceiver<Heard>),
    /// Whether the current device is used over the network.
    over_network: bool,
    phones: BTreeMap<Address, Phone>,
    target: Target,
    state: State,
    pacer: Pacer,
    speed: Speed,
    trace: Trace,
    /// Connected devices that have not asked for input, and since when.
    /// `None` once they were prompted.
    silent: BTreeMap<Address, Option<Instant>>,
}

/// Runs until input or Bluetooth stops. Input always returns to this PC
/// afterwards. Without an `offer`, all known devices are used over the network.
pub async fn run(
    offer: Option<Offer<'_>>,
    input: &mut mpsc::Receiver<Input>,
    controls: &mut Controls,
    network: Network,
) -> Result<()> {
    let mut _agent = None;
    let mut adapter = None;
    let pairing = offer.as_ref().is_some_and(|offer| offer.pairing);
    if let Some(offer) = offer {
        let session = bluer::Session::new().await.context("reach the Bluetooth service")?;
        let found = session.adapter(offer.adapter)?;
        bluetooth::power_on(&found).await?;
        if pairing {
            found.set_pairable(true).await?;
            _agent = Some(pairing_agent(&session).await?);
        }
        adapter = Some(found);
    }
    let pointer_speed = controls.pointer_speed;
    let mut keyboard = Keyboard {
        adapter: adapter.as_ref(),
        controls,
        way_back: None,
        resting: None,
        fast: BTreeMap::new(),
        network,
        heard: mpsc::unbounded_channel(),
        over_network: false,
        phones: BTreeMap::new(),
        target: Target::Pc,
        state: State::default(),
        pacer: Pacer::default(),
        speed: Speed::new(pointer_speed),
        trace: Trace::default(),
        silent: BTreeMap::new(),
    };
    let result = keyboard.run(pairing, input).await;
    keyboard.back_to_pc().await;
    result
}

impl Keyboard<'_> {
    async fn run(&mut self, pairing: bool, input: &mut mpsc::Receiver<Input>) -> Result<()> {
        let mut published = None;
        let mut _advertisement = None;
        if let Some(adapter) = self.adapter {
            published = Some(publish(adapter).await?);
            _advertisement = Some(advertise(adapter, pairing).await?);
            let name = adapter.alias().await?;
            if pairing {
                info!("on the phone, open Settings, Connections, Bluetooth and choose {name}");
            } else {
                info!("waiting for paired devices; use --pair to add a new one");
            }
        } else {
            // The most important ones first.
            let mut names: Vec<_> = self.network.names.clone().into_iter().collect();
            names.sort_by_key(|(_, name)| self.controls.placement.rank(name));
            for (address, name) in names {
                let _ = self.network.wanted.send(Event::Wanted(address, name));
            }
        }
        self.watch_sides();
        let mut check = tokio::time::interval(Duration::from_secs(1));
        let mut shown = None;
        loop {
            // Input comes far more often than anything that needs reporting.
            let used = self.in_use();
            if shown != Some(used) {
                shown = Some(used);
                self.publish_status();
            }
            let due = match self.target {
                Target::Pushing { until, .. } => Some(until),
                _ => self.pacer.due(),
            };
            tokio::select! {
                event = notified(&mut published) => match event {
                    Some((index, CharacteristicControlEvent::Notify(writer))) => self.subscribed(index, writer).await?,
                    Some(_) => {}
                    None => bail!("the Bluetooth service stopped"),
                },
                Some(command) = self.controls.remote.commands.recv() => {
                    self.obey(command).await;
                    shown = None;
                }
                event = input.recv() => {
                    let Some(event) = event else { bail!("input reading stopped") };
                    let toggle = self.controls.toggle.update(event);
                    let next = self.controls.next.update(event);
                    let mut place = None;
                    for (held, side) in &mut self.controls.sides {
                        place = held.update(event).then_some(*side).or(place);
                    }
                    match self.controls.capture {
                        Capture::Devices(_) => self.input(event, toggle).await,
                        Capture::Edges(_) => self.edge_input(event, toggle, next, place).await,
                    }
                }
                Some((address, feature)) = self.network.features.recv() => self.join(address, feature).await,
                Some((address, data)) = self.heard.1.recv() => {
                    self.hear(address, data).await;
                    shown = None;
                }
                _ = check.tick() => {
                    shown = None;
                    self.drop_gone().await;
                    self.watch_sides();
                    if matches!(self.target, Target::Phone(_)) {
                        self.trace.report();
                    }
                    if self.needs_prompt().await? {
                        debug!("offering the keyboard again");
                        drop(published.take());
                        self.phones.clear();
                        if let Some(adapter) = self.adapter {
                            published = Some(publish(adapter).await?);
                        }
                    }
                    if self.controls.placement.refresh() {
                        info!("the devices were arranged anew");
                        self.tell_sides().await;
                    }
                }
                _ = sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => match self.target {
                    // Nobody pushed, the pointer only touched the edge.
                    Target::Pushing { .. } => self.back_to_pc().await,
                    _ => self.flush(false).await,
                },
            }
        }
    }

    /// The device in use, and whether over the network.
    fn in_use(&self) -> Option<(Address, bool)> {
        match self.target {
            Target::Phone(address) => Some((address, self.over_network)),
            _ => None,
        }
    }

    fn publish_status(&self) {
        let network = |address: Address| self.fast.get(&address).is_some_and(|fast| fast.ready);
        let ready = self.ready().into_iter().map(|(a, name)| Ready { network: network(a), name }).collect();
        let status = Status {
            keys_only: matches!(self.controls.capture, Capture::Devices(_)),
            ready,
            current: self.in_use().map(|(address, _)| self.name(address)),
        };
        self.controls.remote.status.send_if_modified(|last| {
            let new = last.as_ref() != Some(&status);
            *last = Some(status);
            new
        });
    }

    /// Does what another program asks.
    async fn obey(&mut self, command: Command) {
        let name = match command {
            Command::SwitchToPc => {
                if self.target != Target::Pc {
                    self.back_to_pc().await;
                }
                return;
            }
            Command::SwitchTo(name) => name,
        };
        let Some((address, _)) = self.ready().into_iter().find(|(_, ready)| *ready == name) else {
            warn!("{name} is not ready");
            return;
        };
        match (&self.controls.capture, self.target) {
            (_, Target::Phone(current)) if current == address => {}
            (Capture::Devices(_), _) => {
                self.release().await;
                if self.controls.toggle.is_empty() {
                    self.enter(address, None).await;
                } else {
                    self.target = Target::Waiting(address);
                }
            }
            (Capture::Edges(_), Target::Phone(current)) => match self.controls.placement.side(&self.name(current)) {
                Some(side) => self.replace(current, address, side).await,
                None => warn!("cannot tell which side {name} should be on"),
            },
            // The desktop only hands over input at the edges.
            (Capture::Edges(_), _) => warn!("push the pointer past an edge to go to {name}"),
        }
    }

    async fn subscribed(&mut self, index: usize, writer: CharacteristicWriter) -> Result<()> {
        let address = writer.device_address();
        let Some(adapter) = self.adapter else { return Ok(()) };
        let device = adapter.device(address)?;
        // Anyone nearby can connect, so only paired devices may receive keys.
        if !device.is_paired().await.unwrap_or(false) {
            warn!("ignoring {address}, which is not paired");
            return Ok(());
        }
        let name = match self.network.names.get(&address) {
            Some(name) => name.clone(),
            None => device.alias().await.unwrap_or_else(|_| address.to_string()),
        };
        let phone = self.phones.entry(address).or_insert_with(|| Phone { name, writers: [const { None }; REPORTS] });
        phone.writers[index] = Some(writer);
        if phone.ready() {
            if !self.fast.contains_key(&address) {
                let _ = self.network.wanted.send(Event::Wanted(address, phone.name.clone()));
            }
            self.explain(address);
        }
        Ok(())
    }

    /// Tells how to go to a device that is ready.
    fn explain(&self, address: Address) {
        let name = self.name(address);
        match self.controls.capture {
            Capture::Devices(_) => info!("{name} is ready: press the hotkey to switch to it"),
            Capture::Edges(_) => match self.controls.placement.side(&name) {
                Some(side) => info!("{name} is ready: push the pointer {}", towards(side)),
                None => info!("{name} is ready: push the pointer past the edge nearest to it"),
            },
        }
    }

    async fn drop_gone(&mut self) {
        let gone: Vec<_> = self.phones.iter().filter(|(_, p)| p.gone()).map(|(a, _)| *a).collect();
        for address in gone {
            self.lose(address).await;
        }
    }

    async fn lose(&mut self, address: Address) {
        if let Some(phone) = self.phones.remove(&address) {
            info!("{} disconnected", phone.name);
        }
        self.fast.remove(&address);
        let _ = self.network.wanted.send(Event::Gone(address));
        if self.target.address() == Some(address) {
            self.back_to_pc().await;
        }
    }

    /// A paired phone remembers its subscription and does not repeat it when it
    /// comes back, but BlueZ forgets where to send the input. Offering the
    /// service again makes the phone subscribe anew. This also interrupts other
    /// phones for a moment, so it waits until none is in use.
    async fn needs_prompt(&mut self) -> Result<bool> {
        let Some(adapter) = self.adapter else { return Ok(false) };
        let mut connected = BTreeSet::new();
        for address in adapter.device_addresses().await? {
            if self.phones.get(&address).is_some_and(Phone::ready) {
                continue;
            }
            let device = adapter.device(address)?;
            if !device.is_connected().await.unwrap_or(false) || !device.is_paired().await.unwrap_or(false) {
                continue;
            }
            // Leave headphones, mice and the like alone.
            let icon = device.icon().await.ok().flatten().unwrap_or_default();
            if icon.starts_with("audio") || icon.starts_with("input") {
                continue;
            }
            connected.insert(address);
        }
        self.silent.retain(|address, _| connected.contains(address));
        let now = Instant::now();
        for address in connected {
            self.silent.entry(address).or_insert(Some(now));
        }
        let overdue = self.silent.values().flatten().any(|since| now - *since >= GRACE);
        if !overdue || self.target != Target::Pc {
            return Ok(false);
        }
        self.silent.values_mut().for_each(|since| *since = None);
        Ok(true)
    }

    /// The next ready phone after the current one, or this PC after the last.
    fn next(&self) -> Target {
        let after = self.target.address();
        let ready = self.ready();
        let at = after.and_then(|after| ready.iter().position(|(a, _)| *a == after)).map_or(0, |at| at + 1);
        ready.get(at).map_or(Target::Pc, |(address, _)| Target::Waiting(*address))
    }

    async fn input(&mut self, event: Input, hotkey: bool) {
        if hotkey {
            let next = self.next();
            self.release().await;
            match next {
                Target::Pc => {
                    if self.target == Target::Pc {
                        info!("no phone or tablet is ready yet");
                    }
                    self.back_to_pc().await;
                }
                other => self.target = other,
            }
            return;
        }
        match self.target {
            Target::Waiting(address) if self.controls.toggle.is_empty() => self.enter(address, None).await,
            Target::Phone(_) => self.forward(event.kind).await,
            _ => {}
        }
    }

    fn name(&self, address: Address) -> String {
        let known = self.network.names.get(&address).or_else(|| self.phones.get(&address).map(|p| &p.name));
        known.cloned().unwrap_or_else(|| address.to_string())
    }

    /// Starts using a device, over the network if it is there, with the
    /// pointer at the edge that leads back.
    async fn enter(&mut self, address: Address, side: Option<Side>) {
        self.state = State::default();
        self.pacer = Pacer::default();
        self.controls.capture.take();
        self.target = Target::Phone(address);
        self.over_network = self.fast.get(&address).is_some_and(|fast| fast.ready);
        // Over Bluetooth, go on looking for the better connection.
        let _ = self.network.wanted.send(Event::Busy(self.over_network));
        let how = if self.over_network { "over the network" } else { "over Bluetooth" };
        info!("controlling {} {how}", self.name(address));
        let network = self
            .fast
            .get(&address)
            .filter(|_| self.over_network)
            .map(|fast| (fast.feature.peer, fast.feature.interface.clone()));
        self.trace.start(network);
        if self.over_network
            && let Some(side) = side
        {
            self.settle(address, side).await;
        }
        if self.over_network
            && let Some(fast) = self.fast.get_mut(&address)
        {
            let messages = match side {
                Some(side) => fast.control.enter(side),
                None => fast.control.take().into_iter().collect(),
            };
            self.send_fast(address, messages).await;
        }
        if let Some(side) = side
            && !self.over_network
        {
            self.way_back = Some((side, Return::default()));
            let (x, y) = park(side);
            self.send(self.state.movement(x, y)).await;
            self.pacer.hold(Instant::now() + SETTLE);
        }
    }

    /// Tells a device its side before the pointer goes there. A device that gets
    /// both at once may ignore all input afterwards.
    async fn settle(&mut self, address: Address, side: Side) {
        if let Some(message) = self.fast.get_mut(&address).and_then(|fast| fast.control.place(side)) {
            self.send_fast(address, vec![message]).await;
            sleep(ARRANGE).await;
        }
    }

    /// Takes over a connection made by the network side.
    async fn join(&mut self, address: Address, mut feature: Feature) {
        if self.adapter.is_some() && !self.phones.contains_key(&address) {
            return;
        }
        let mut incoming = feature.take_incoming();
        let heard = self.heard.0.clone();
        let mut reader = JoinSet::new();
        reader.spawn(async move {
            while let Some(data) = incoming.recv().await {
                if heard.send((address, data)).is_err() {
                    return;
                }
            }
            let _ = heard.send((address, Err(anyhow!("connection closed"))));
        });
        let side = self.controls.placement.guess(&self.name(address));
        let mut control = Control::new(&feature.own_address, self.network.screen, side);
        control.wheel_step = self.controls.wheel_step;
        control.guessed = self.controls.placement.side(&self.name(address)).is_none();
        let messages = control.introduce();
        self.fast.insert(address, Fast { feature, control, ready: false, _reader: reader });
        self.send_fast(address, messages).await;
    }

    async fn hear(&mut self, address: Address, data: Result<Vec<u8>>) {
        let Some(fast) = self.fast.get_mut(&address) else { return };
        let actions = match data.and_then(|data| fast.control.receive(&data)) {
            Ok(actions) => actions,
            Err(error) => return self.slow_down(address, &error).await,
        };
        for action in actions {
            match action {
                Action::Send(message) => self.send_fast(address, vec![message]).await,
                Action::Ready => {
                    if let Some(fast) = self.fast.get_mut(&address) {
                        fast.ready = true;
                    }
                    self.watch_sides();
                    if self.phones.contains_key(&address) {
                        info!("{} moves to the network the next time you go to it", self.name(address));
                    } else {
                        self.explain(address);
                    }
                }
                Action::FocusReturned if self.over_network && self.target == Target::Phone(address) => {
                    self.return_from(address, false).await;
                    self.back_to_pc().await;
                }
                Action::FocusReturned => {}
                Action::Moved(side) => {
                    let name = self.name(address);
                    info!("{name} was moved: it is {} now", place_of(side));
                    self.controls.placement.put(&name, side);
                    self.tell_sides().await;
                }
                Action::Disconnected => {
                    return self.slow_down(address, &anyhow!("the device ended Multi control")).await;
                }
            }
        }
    }

    async fn send_fast(&mut self, address: Address, messages: Vec<Vec<u8>>) {
        for message in messages {
            let Some(fast) = self.fast.get_mut(&address) else { return };
            if let Err(error) = fast.feature.sender.send(&message).await {
                return self.slow_down(address, &error).await;
            }
        }
    }

    /// Lets go of everything held on a device that is used over the network.
    async fn return_from(&mut self, address: Address, tell: bool) {
        if let Some(fast) = self.fast.get_mut(&address) {
            let messages = fast.control.release(tell);
            // Boxed, because a failure to send comes back here.
            Box::pin(self.send_fast(address, messages)).await;
        }
    }

    /// Lets the desktop watch every edge that leads to a device.
    fn watch_sides(&self) {
        if let Capture::Edges(asks) = &self.controls.capture {
            let ready = self.ready();
            let names: Vec<_> = ready.iter().map(|(_, name)| name.as_str()).collect();
            let _ = asks.send(Ask::Watch(self.controls.placement.edges(&names)));
        }
    }

    /// Tells every connected device where it is next to this PC.
    async fn tell_sides(&mut self) {
        self.watch_sides();
        let mut messages = Vec::new();
        for (address, fast) in &mut self.fast {
            let Some(name) = self.network.names.get(address).or_else(|| self.phones.get(address).map(|p| &p.name))
            else {
                continue;
            };
            if !fast.ready {
                continue;
            }
            messages.extend(fast.control.place(self.controls.placement.guess(name)).map(|m| (*address, m)));
        }
        for (address, message) in messages {
            self.send_fast(address, vec![message]).await;
        }
    }

    /// Puts the device in use on another side.
    async fn relocate(&mut self, address: Address, side: Side) {
        // The device saw the keys of the combination.
        if self.over_network {
            // Without leaving it, because its virtual mouse may not survive that.
            let messages = self.fast.get_mut(&address).map(|fast| fast.control.let_go()).unwrap_or_default();
            self.send_fast(address, messages).await;
            self.settle(address, side).await;
        } else {
            let reports = self.state.release();
            self.send(reports).await;
            self.way_back = Some((side, Return::anywhere()));
        }
        let name = self.name(address);
        info!("{name} is {} now", place_of(side));
        self.controls.placement.put(&name, side);
        self.tell_sides().await;
    }

    /// Goes on over Bluetooth when the network connection is gone.
    async fn slow_down(&mut self, address: Address, error: &anyhow::Error) {
        if self.fast.remove(&address).is_none() {
            return;
        }
        let fallback = self.phones.get(&address).is_some_and(Phone::ready);
        let what = if fallback { "is back on Bluetooth" } else { "disconnected" };
        info!("{} {what}: {error:#}", self.name(address));
        if fallback || self.adapter.is_none() {
            let _ = self.network.wanted.send(Event::Wanted(address, self.name(address)));
        }
        if self.over_network && self.target == Target::Phone(address) {
            self.over_network = false;
            let _ = self.network.wanted.send(Event::Busy(false));
            self.state = State::default();
            if !fallback {
                self.target = Target::Pc;
                return self.leave();
            }
            let side = self.controls.placement.side(&self.name(address));
            self.way_back = side.map(|side| (side, Return::anywhere()));
        }
    }

    async fn forward(&mut self, kind: Kind) {
        self.trace.received(kind);
        if let Kind::Move(x, y) = kind {
            self.pacer.add(x, y);
            return self.flush(false).await;
        }
        if let Target::Phone(address) = self.target
            && self.over_network
        {
            let packet = self.fast.get_mut(&address).and_then(|fast| fast.control.translate(kind));
            if let Some(packet) = packet {
                self.flush(true).await;
                self.send_fast(address, vec![packet]).await;
            }
            return;
        }
        let reports = self.state.apply(kind);
        if !reports.is_empty() {
            // The pointer must arrive before what happens at its position.
            self.flush(true).await;
            self.send(reports).await;
        }
    }

    /// Ready devices, the most important one first.
    fn ready(&self) -> Vec<(Address, String)> {
        let bluetooth = self.phones.iter().filter(|(_, p)| p.ready()).map(|(a, _)| *a);
        let network = self.fast.iter().filter(|(_, f)| f.ready).map(|(a, _)| *a);
        let addresses: BTreeSet<Address> = bluetooth.chain(network).collect();
        let mut ready: Vec<_> = addresses.into_iter().map(|a| (a, self.name(a))).collect();
        ready.sort_by_key(|(_, name)| self.controls.placement.rank(name));
        ready
    }

    async fn edge_input(&mut self, event: Input, toggle: bool, next: bool, place: Option<Side>) {
        match (event.kind, self.target) {
            (Kind::Edge(_), _) if self.rests(Instant::now()) => self.controls.capture.give_back(NEAR),
            (Kind::Edge(side), _) => {
                self.release().await;
                self.target = self.choose(side);
                if self.target == Target::Pc {
                    self.controls.capture.give_back(NEAR);
                }
            }
            (_, Target::Pc | Target::Waiting(_)) => {}
            (Kind::Freed, _) => self.back_to_pc().await,
            (Kind::Move(x, y), Target::Pushing { address, side, pushed, until }) => {
                let step = outward(side, x as f32, y as f32);
                // A hand is never quite straight, so small steps back are fine.
                let pushed = if pushed + step > -SLACK { (pushed + step).max(0.0) } else { -1.0 };
                let until = if step > 0.0 { Instant::now() + PUSH_TIME } else { until };
                if pushed >= PUSH {
                    self.arrive(address, side).await;
                } else if pushed < 0.0 {
                    self.back_to_pc().await;
                } else {
                    self.target = Target::Pushing { address, side, pushed, until };
                }
            }
            // Typing or clicking at the edge is meant for this PC.
            (_, Target::Pushing { .. }) => self.back_to_pc().await,
            (_, Target::Phone(_)) if toggle => self.back_to_pc().await,
            (_, Target::Phone(address)) if next => self.correct(address).await,
            (_, Target::Phone(address)) if place.is_some() => {
                self.relocate(address, place.expect("checked")).await;
            }
            (Kind::Gesture(gesture), Target::Phone(address)) => self.gesture(address, gesture).await,
            (kind, Target::Phone(_)) => {
                let back = match (kind, &mut self.way_back) {
                    (Kind::Move(x, y), Some((side, way_back))) => {
                        let done = way_back.moved(outward(*side, x as f32, y as f32));
                        if self.state.dragging() {
                            way_back.stay();
                        }
                        done && !self.state.dragging()
                    }
                    _ => false,
                };
                if back {
                    self.back_to_pc().await;
                } else {
                    self.forward(kind).await;
                }
            }
        }
    }

    /// Does what a gesture means on Android, mostly with its own key combinations.
    async fn gesture(&mut self, address: Address, gesture: Gesture) {
        use evdev::KeyCode as K;
        info!("{}: {gesture:?}", self.name(address));
        match gesture {
            Gesture::Home => self.press(&[K::KEY_HOMEPAGE]).await,
            Gesture::SplitScreen => self.press(&[K::KEY_LEFTMETA, K::KEY_LEFTCTRL, K::KEY_LEFT]).await,
            // The key Android itself has for this, which Bluetooth keyboards cannot send.
            Gesture::Notifications if self.over_network => self.press(&[K(NOTIFICATIONS)]).await,
            Gesture::Notifications => self.press(&[K::KEY_LEFTMETA, K::KEY_N]).await,
            Gesture::QuickPanel => self.pull_down(address).await,
        }
    }

    /// Presses keys together, and lets them go in the opposite order.
    async fn press(&mut self, keys: &[evdev::KeyCode]) {
        let down = keys.iter().map(|key| Kind::Key(*key, 1));
        let up = keys.iter().rev().map(|key| Kind::Key(*key, 0));
        for kind in down.chain(up) {
            self.forward(kind).await;
            sleep(STEP).await;
        }
    }

    /// Pulls down the quick panel. It has no key combination, so this drags the
    /// top right corner of the screen, like a finger.
    async fn pull_down(&mut self, address: Address) {
        self.flush(true).await;
        let side = self.controls.placement.guess(&self.name(address));
        if self.over_network {
            // The corner must not lead back to this PC meanwhile.
            if matches!(side, Side::Left | Side::Below) {
                self.settle(address, Side::Right).await;
            }
            self.nudge(address, 10_000, -10_000).await;
            sleep(SETTLE).await;
            self.nudge(address, -CORNER, 0).await;
        } else {
            self.send(self.state.movement(10_000, -10_000)).await;
            sleep(SETTLE).await;
            self.send(self.state.movement(-20, 0)).await;
            self.way_back = self.way_back.take().map(|(side, _)| (side, Return::top_right(side)));
        }
        sleep(SETTLE).await;
        self.forward(Kind::Key(evdev::KeyCode::BTN_LEFT, 1)).await;
        for _ in 0..PULL {
            sleep(STEP).await;
            if self.over_network {
                self.nudge(address, 0, PULL_STEP).await;
            } else {
                self.send(self.state.movement(0, PULL_STEP)).await;
            }
        }
        sleep(STEP).await;
        self.forward(Kind::Key(evdev::KeyCode::BTN_LEFT, 0)).await;
        if self.over_network {
            self.settle(address, side).await;
        }
        self.pacer.hold(Instant::now() + SETTLE);
    }

    /// Moves the pointer of a device on the network, as it is.
    async fn nudge(&mut self, address: Address, x: i32, y: i32) {
        let Some(fast) = self.fast.get_mut(&address) else { return };
        for packet in motion(x, y, STEP.as_millis() as u8) {
            if let Err(error) = fast.feature.sender.send_fast(&packet).await {
                return self.slow_down(address, &error).await;
            }
        }
    }

    fn rests(&mut self, now: Instant) -> bool {
        let rests = self.resting.is_some_and(|until| now < until);
        self.resting = self.resting.filter(|_| rests).map(|until| until.max(now + REST_PUSHED));
        rests
    }

    /// What a push against `side` leads to.
    fn choose(&self, side: Side) -> Target {
        let ready = self.ready();
        let names: Vec<_> = ready.iter().map(|(_, name)| name.as_str()).collect();
        let chosen = self.controls.placement.choose(side, &names);
        match ready.iter().find(|(_, name)| Some(name.as_str()) == chosen) {
            Some((address, _)) => {
                Target::Pushing { address: *address, side, pushed: 0.0, until: Instant::now() + PUSH_TIME }
            }
            None => Target::Pc,
        }
    }

    /// Goes to a device through an edge, which becomes its side.
    async fn arrive(&mut self, address: Address, side: Side) {
        let name = self.name(address);
        self.controls.placement.put(&name, side);
        self.enter(address, Some(side)).await;
        self.tell_sides().await;
    }

    /// Goes to the other device instead, and swaps their sides.
    async fn correct(&mut self, current: Address) {
        let ready = self.ready();
        let at = ready.iter().position(|(a, _)| *a == current).unwrap_or(0);
        let (other, side) = (ready[(at + 1) % ready.len().max(1)].0, self.controls.placement.side(&self.name(current)));
        let Some(side) = side.filter(|_| other != current) else {
            info!("no other phone or tablet is ready");
            return;
        };
        self.replace(current, other, side).await;
    }

    /// Goes from `current`, which is on `side`, to `other`, and swaps their sides.
    async fn replace(&mut self, current: Address, other: Address, side: Side) {
        let (from, to) = (self.name(current), self.name(other));
        self.release().await;
        self.controls.placement.swap(&from, &to);
        info!("{to} is {} now", place_of(side));
        self.arrive(other, side).await;
    }

    async fn flush(&mut self, force: bool) {
        if let Some((x, y, elapsed)) = self.pacer.take(Instant::now(), force) {
            let from = (x, y);
            let (x, y) = self.speed.even_out(x, y, Instant::now().into_std());
            self.trace.moved(from, (x, y));
            if (x, y) == (0, 0) {
                return;
            }
            if let Target::Phone(address) = self.target
                && self.over_network
                && let Some(fast) = self.fast.get_mut(&address)
            {
                let since = Instant::now().into_std();
                let mut reliable = false;
                for packet in motion(x, y, elapsed.min(CATCH_UP)) {
                    match fast.feature.sender.send_fast(&packet).await {
                        Ok(tcp) => reliable = tcp,
                        Err(error) => return self.slow_down(address, &error).await,
                    }
                }
                self.trace.sent(since, reliable);
                return;
            }
            let since = Instant::now().into_std();
            self.send(self.state.movement(x, y)).await;
            self.trace.sent(since, false);
        }
    }

    async fn send(&mut self, reports: Vec<Report>) {
        let Target::Phone(address) = self.target else {
            return;
        };
        let result = match self.phones.get(&address) {
            Some(phone) => phone.send(reports).await,
            None => Err(anyhow::anyhow!("not connected")),
        };
        if let Err(error) = result {
            warn!("could not reach the phone: {error:#}");
            // Not `lose`, which would send again.
            self.phones.remove(&address);
            self.target = Target::Pc;
            self.leave();
        }
    }

    /// Gives input back after using a device.
    fn leave(&mut self) {
        self.trace.stop();
        let _ = self.network.wanted.send(Event::Busy(false));
        self.controls.capture.give_back(FAR);
        self.resting = Some(Instant::now() + REST);
    }

    /// Lets go of every key on the current phone.
    async fn release(&mut self) {
        if let Target::Phone(address) = self.target {
            if self.over_network {
                return self.return_from(address, true).await;
            }
            let reports = self.state.release();
            self.send(reports).await;
        }
    }

    async fn back_to_pc(&mut self) {
        self.release().await;
        if matches!(self.target, Target::Phone(_)) {
            info!("controlling this PC");
            self.leave();
        } else {
            self.controls.capture.give_back(NEAR);
        }
        self.way_back = None;
        self.over_network = false;
        self.target = Target::Pc;
        self.pacer = Pacer::default();
    }
}
