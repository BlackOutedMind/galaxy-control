//! Finds the phone over Bluetooth and opens its command channel.

use std::collections::{BTreeSet, HashMap};
use std::io::ErrorKind;
use std::pin::pin;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, ensure};
use bluer::l2cap::{FlowControl, PSM_LE_DYN_START, PSM_LE_MAX, Security, SecurityLevel, Socket, SocketAddr, Stream};
use bluer::{Adapter, AdapterEvent, Address, AddressType, DiscoveryFilter, DiscoveryTransport};
use futures::StreamExt;
use tokio::time::{Instant, sleep, timeout};
use tracing::{debug, info, trace};

use crate::advert::{self, Advert, COMPANY_ID, Reject};

pub struct Found {
    adapter: Address,
    address: Address,
    kind: AddressType,
    psm: u16,
    /// Which of the wanted devices it is.
    pub index: usize,
}

/// Turns Bluetooth on if it is off.
pub async fn power_on(adapter: &Adapter) -> Result<()> {
    if adapter.is_powered().await.context("find the Bluetooth adapter")? {
        return Ok(());
    }
    info!("Bluetooth is off; turning it on");
    adapter.set_powered(true).await.context(
        "Bluetooth is off and could not be turned on; try `rfkill unblock bluetooth`, or turn it on in your settings",
    )
}

/// One Samsung advert, heard just now.
pub struct Heard {
    pub address: Address,
    pub length: usize,
    pub advert: Result<Advert, Reject>,
}

/// Reports Samsung adverts, and `None` for those of other makers, until `heard`
/// returns something.
pub async fn listen<T>(
    adapter: &Adapter,
    fingerprint: &[u8],
    mut heard: impl FnMut(Option<Heard>) -> Option<T>,
) -> Result<T> {
    let filter = DiscoveryFilter { transport: DiscoveryTransport::Le, duplicate_data: true, ..Default::default() };
    adapter.set_discovery_filter(filter).await?;
    let mut events = pin!(adapter.discover_devices_with_changes().await?);
    while let Some(event) = events.next().await {
        let AdapterEvent::DeviceAdded(address) = event else { continue };
        let device = adapter.device(address)?;
        // BlueZ remembers devices that are gone, but not how strong they were.
        if !matches!(device.rssi().await, Ok(Some(_))) {
            continue;
        }
        let data = device.manufacturer_data().await.ok().flatten().and_then(|mut data| data.remove(&COMPANY_ID));
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as u64;
        let found =
            data.map(|data| Heard { address, length: data.len(), advert: advert::parse(&data, fingerprint, now) });
        if let Some(result) = heard(found) {
            return Ok(result);
        }
    }
    Err(anyhow!("Bluetooth stopped searching"))
}

/// How long to wait for an advert that says which device it is from.
const NAMELESS: Duration = Duration::from_secs(4);

/// Puts together what several adverts of one sender say.
#[derive(Default)]
struct Sender {
    since: Option<Instant>,
    advert: Advert,
}

/// Waits for an advert from one of `peers`, devices of this account.
pub async fn find(adapter: &Adapter, fingerprint: &[u8], peers: &[[u8; 6]]) -> Result<Found> {
    // Which device to assume when an advert does not say. Signing in fails if
    // it is another one, so the next search assumes the next one.
    static GUESS: AtomicUsize = AtomicUsize::new(0);
    let mut senders: HashMap<Address, Sender> = HashMap::new();
    let (address, psm, index) = listen(adapter, fingerprint, |heard| {
        let heard = heard?;
        let advert = match heard.advert {
            Ok(advert) => advert,
            Err(reason) => {
                trace!("Samsung advert of {} bytes: {reason:?}", heard.length);
                return None;
            }
        };
        let sender = senders.entry(heard.address).or_default();
        let since = *sender.since.get_or_insert_with(Instant::now);
        sender.advert.psm = advert.psm.or(sender.advert.psm);
        if !advert.address_hint.is_empty() {
            sender.advert.address_hint = advert.address_hint;
        }
        let known = &sender.advert;
        let named = !known.address_hint.is_empty();
        let index = peers.iter().position(|peer| known.is_from(*peer) || heard.address.0 == *peer);
        trace!("advert from this account: channel {:?}, named {named}, wanted {}", known.psm, index.is_some());
        let psm = known.psm?;
        if index.is_none() && !named && since.elapsed() >= NAMELESS && !peers.is_empty() {
            return Some((heard.address, psm, GUESS.fetch_add(1, Ordering::Relaxed) % peers.len()));
        }
        Some((heard.address, psm, index?))
    })
    .await?;
    let kind = adapter.device(address)?.address_type().await.unwrap_or(AddressType::LePublic);
    Ok(Found { adapter: adapter.address().await?, address, kind, psm, index })
}

/// How often to try again when the device ends the link.
const RETRIES: u32 = 4;
/// How long to wait for an answer.
const PATIENCE: Duration = Duration::from_secs(6);
/// How long to wait for an old link to end.
const HANG_UP: Duration = Duration::from_secs(3);

#[derive(Debug, thiserror::Error)]
#[error("no answer")]
struct Unanswered {
    /// Whether at least the link was there.
    linked: bool,
}

/// Opens the channel and returns it with the largest write it accepts. With
/// `free`, nothing else needs the Bluetooth link to the device `peer`, called
/// `name`, so it may be ended.
pub async fn connect(found: &Found, peer: [u8; 6], name: &str, free: bool) -> Result<(Stream, usize)> {
    ensure!((PSM_LE_DYN_START..=PSM_LE_MAX).contains(&found.psm), "the phone advertised a bad channel");
    let mut tries = 0;
    let stream = loop {
        let error = match dial(found, SecurityLevel::Low).await {
            Ok(stream) => break stream,
            Err(error) => error,
        };
        let kind = error.downcast_ref::<std::io::Error>().map(std::io::Error::kind);
        // The phone accepts this channel unpaired, because it signs in with the
        // Samsung account. Ask for a paired link only if it turns that down.
        if matches!(kind, Some(ErrorKind::ConnectionRefused | ErrorKind::PermissionDenied)) {
            info!("unpaired connection failed ({error:#}); trying a paired one");
            break dial(found, SecurityLevel::High).await?;
        }
        debug!("could not open the channel: {error:#}");
        let linked = error.downcast_ref::<Unanswered>().map(|unanswered| unanswered.linked);
        if linked == Some(true) {
            break encrypted(found, name).await?;
        }
        tries += 1;
        let again = match kind {
            Some(ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted) => tries <= RETRIES,
            _ => linked.is_some() && tries == 1,
        };
        // A device that is paired as well may have another link to this PC, such as
        // the Bluetooth keyboard's. It ends that one and this channel with it, or it
        // cannot take a second one at all.
        let ended = match links(found, peer, name, free && again).await {
            Ok(ended) => ended,
            Err(error) => {
                debug!("could not end the old link: {error:#}");
                false
            }
        };
        if !again || (linked.is_some() && !ended) {
            return Err(error);
        }
        sleep(Duration::from_millis(400) * tries).await;
    };
    let mtu = stream.as_ref().send_mtu().context("read the Bluetooth packet size")?;
    Ok((stream, mtu.into()))
}

/// Opens the channel to a paired device that ignored it without encryption.
async fn encrypted(found: &Found, name: &str) -> Result<Stream> {
    // Without a usable key this asks to pair, which would be a nuisance every time.
    static TRIED: Mutex<BTreeSet<Address>> = Mutex::new(BTreeSet::new());
    let advice = || {
        format!(
            "{name} does not answer over Bluetooth; its pairing with this PC may be out of date. Remove {name} from \
             this PC's Bluetooth settings, every entry of it, and this PC from {name}'s"
        )
    };
    let device = adapter(found.adapter).await?.device(found.address)?;
    ensure!(device.is_paired().await.unwrap_or(false), "{name} does not answer over Bluetooth");
    ensure!(TRIED.lock().expect("no panics").insert(found.address), advice());
    debug!("trying again with encryption");
    dial(found, SecurityLevel::Medium).await.with_context(advice)
}

async fn adapter(address: Address) -> Result<Adapter> {
    let session = bluer::Session::new().await?;
    for name in session.adapter_names().await? {
        let adapter = session.adapter(&name)?;
        if adapter.address().await? == address {
            return Ok(adapter);
        }
    }
    Err(anyhow!("the Bluetooth adapter is gone"))
}

/// Logs what this PC is connected to over Bluetooth, without telling who it is.
/// With `end`, ends the links to the device, and returns whether there were any.
async fn links(found: &Found, peer: [u8; 6], name: &str, end: bool) -> Result<bool> {
    let adapter = adapter(found.adapter).await?;
    let mut ended = false;
    for address in adapter.device_addresses().await? {
        let device = adapter.device(address)?;
        let advertised = address == found.address;
        let connected = device.is_connected().await.unwrap_or(false);
        if !connected && !advertised {
            continue;
        }
        let paired = device.is_paired().await.unwrap_or(false);
        let kind = device.address_type().await.ok();
        let account = address.0 == peer;
        let same = advertised
            || account
            || device.alias().await.is_ok_and(|alias| alias.trim().eq_ignore_ascii_case(name.trim()));
        debug!(advertised, account, same, connected, paired, ?kind, "Bluetooth device");
        if end && same && connected {
            debug!("ending an older Bluetooth link to the device");
            // BlueZ may never answer when the device connects again at once.
            match timeout(HANG_UP, device.disconnect()).await {
                Ok(result) => result?,
                Err(_) => debug!("the link did not end in time"),
            }
            ended = true;
        }
    }
    Ok(ended)
}

async fn dial(found: &Found, level: SecurityLevel) -> Result<Stream> {
    let socket = Socket::<Stream>::new_stream()?;
    socket.bind(SocketAddr::new(found.adapter, AddressType::LePublic, 0))?;
    socket.set_flow_control(FlowControl::Le)?;
    socket.set_security(Security { level, key_size: 0 })?;
    let target = SocketAddr::new(found.address, found.kind, found.psm);
    let mut opening = pin!(async {
        let stream = socket.connect(target).await?;
        established(&stream).await?;
        Ok(stream)
    });
    if let Ok(result) = timeout(PATIENCE, &mut opening).await {
        return result;
    }
    // Still waiting, so this tells which part is missing.
    let device = adapter(found.adapter).await?.device(found.address)?;
    let linked = device.is_connected().await.unwrap_or(false);
    debug!("no answer after {PATIENCE:?}; {}", if linked { "only the channel is missing" } else { "there is no link" });
    Err(Unanswered { linked }.into())
}

/// `connect` in bluer can return while the link is still being set up. The
/// kernel only reports a packet size once it is, and reading fails if it never is.
async fn established(stream: &Stream) -> Result<()> {
    let mut check = tokio::time::interval(Duration::from_millis(20));
    let mut byte = [0];
    loop {
        tokio::select! {
            _ = check.tick() => if stream.as_ref().send_mtu().is_ok() { return Ok(()) },
            read = stream.peek(&mut byte) => {
                ensure!(read? > 0, "the phone closed the channel");
                return Ok(());
            }
        }
    }
}
