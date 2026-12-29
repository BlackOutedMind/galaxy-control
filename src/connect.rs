//! Opens Samsung's Multi Control to a device: found over Bluetooth, then used
//! over the network. Without a network in common, this PC opens a hotspot.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use bluer::Address;
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tracing::{debug, info};

use crate::auth::{Credentials, DeviceInfo};
use crate::bluetooth::{self, Found};
use crate::feature::{self, Feature, Options, Refused};
use crate::hotspot::Hotspot;
use crate::link::Identity;
use crate::network::Network;

/// How long to look for a device that is already known to be near.
pub const SEARCH: Duration = Duration::from_secs(25);
const DAMAGED: &str = "the stored sign-in is damaged; sign in again";
const NOT_FOUND: &str =
    "no sign of it over Bluetooth; is it near, awake, and is Multi control on? `galaxy-control check` tells more";
/// How long a phone gets to join the hotspot by hand.
const JOIN: Duration = Duration::from_secs(120);
/// Searching slows the Bluetooth link, so stop when it is not going to work.
const ATTEMPTS: u32 = 3;

pub struct Settings {
    pub adapter: String,
    pub interface: Option<String>,
    /// Ports the phone may connect to.
    pub feature_port: u16,
    pub command_port: u16,
    /// Whether the Bluetooth keyboard is not in use.
    pub only: bool,
    /// Whether to open a hotspot when there is no network in common.
    pub hotspot: bool,
    /// Whether to send movement over TCP too.
    pub reliable: bool,
}

pub struct Connector {
    settings: Settings,
    hotspot: Option<Hotspot>,
}

/// Whether Multi Control may run on it. Watches, earbuds and TVs cannot.
pub fn capable(device: &DeviceInfo) -> bool {
    let model = device.device_model.to_uppercase();
    let other = ["SM-R", "SM-L"].iter().any(|prefix| model.starts_with(prefix));
    model.starts_with("SM-") && !other && address_bytes(&device.bt_address).is_ok()
}

pub fn address_bytes(text: &str) -> Result<[u8; 6]> {
    hex::decode(text.replace([':', '-'], ""))
        .ok()
        .and_then(|b| b.try_into().ok())
        .context("the account lists a device without a Bluetooth address")
}

fn needs_network(error: &anyhow::Error) -> bool {
    error.downcast_ref::<Refused>().is_some_and(Refused::needs_network)
}

impl Connector {
    pub fn new(settings: Settings) -> Self {
        Self { settings, hotspot: None }
    }

    /// Looks for a while for any of `devices`.
    async fn search(&self, credentials: &Credentials, devices: &[&DeviceInfo]) -> Result<Found> {
        let fingerprint = hex::decode(&credentials.user_fingerprint).context(DAMAGED)?;
        let peers = devices.iter().map(|d| address_bytes(&d.bt_address)).collect::<Result<Vec<_>>>()?;
        let adapter = bluer::Session::new().await?.adapter(&self.settings.adapter)?;
        bluetooth::power_on(&adapter).await?;
        timeout(SEARCH, bluetooth::find(&adapter, &fingerprint, &peers)).await.map_err(|_| anyhow!(NOT_FOUND))?
    }

    /// Connects to `device`, which was just found.
    pub async fn connect(&mut self, credentials: &Credentials, device: &DeviceInfo, found: &Found) -> Result<Feature> {
        if self.hotspot.is_none() {
            let error = match Network::detect(self.settings.interface.as_deref()) {
                Ok(network) => {
                    let refusal = match self.attempt(credentials, device, Some(found), network.clone()).await {
                        Err(error) if needs_network(&error) => error,
                        other => return other,
                    };
                    debug!("{refusal:#}; introducing this PC");
                    network.introduce().await?;
                    match self.attempt(credentials, device, None, network).await {
                        Ok(feature) => return Ok(feature),
                        // The refusal stands, however the second try went wrong.
                        Err(error) => debug!("still not accepted: {error:#}"),
                    }
                    refusal
                }
                Err(error) => error,
            };
            if !self.settings.hotspot {
                return Err(error);
            }
            info!("no network in common ({error:#})");
            // Kept before it starts, so that `close` also works half-way.
            let hotspot = self.hotspot.insert(Hotspot::prepare().await?);
            if let Err(error) = hotspot.open().await {
                self.give_up().await;
                return Err(error);
            }
        }
        let result = self.join(credentials, device).await;
        if result.is_err() {
            self.give_up().await;
        }
        result
    }

    /// Closes a hotspot that did not help, and does not cut off this PC's Wi-Fi
    /// for it again.
    async fn give_up(&mut self) {
        self.settings.hotspot = false;
        self.close().await;
    }

    async fn join(&self, credentials: &Credentials, device: &DeviceInfo) -> Result<Feature> {
        let hotspot = self.hotspot.as_ref().context("the hotspot is closed")?;
        let first = self.attempt(credentials, device, None, hotspot.network()?).await;
        let Err(error) = first else { return first };
        info!("the phone did not join the hotspot by itself ({error:#})");
        hotspot.show_code();
        let until = Instant::now() + JOIN;
        loop {
            sleep(Duration::from_secs(8)).await;
            match self.attempt(credentials, device, None, hotspot.network()?).await {
                Err(error) if Instant::now() < until => debug!("not yet: {error:#}"),
                other => return other,
            }
        }
    }

    async fn attempt(
        &self,
        credentials: &Credentials,
        device: &DeviceInfo,
        found: Option<&Found>,
        network: Network,
    ) -> Result<Feature> {
        let account_key = credentials.account_key().context(DAMAGED)?;
        let address = credentials.bt_address_bytes()?;
        let peer = address_bytes(&device.bt_address)?;
        let again;
        let found = match found {
            Some(found) => found,
            None => {
                again = self.search(credentials, &[device]).await?;
                &again
            }
        };
        let (stream, mtu) = bluetooth::connect(found, peer, &device.device_name, self.settings.only)
            .await
            .context("open the Bluetooth channel")?;
        let options = Options {
            identity: Identity { account_key, address, revision: credentials.revision, peer },
            network,
            feature_port: self.settings.feature_port,
            command_port: self.settings.command_port,
            offer: self.hotspot.as_ref().map(Hotspot::offer),
            reliable: self.settings.reliable,
        };
        feature::open(stream, mtu, &options).await
    }

    /// Closes the hotspot, if one is open.
    pub async fn close(&mut self) {
        if let Some(hotspot) = self.hotspot.take() {
            hotspot.stop().await;
        }
    }
}

/// What Bluetooth mode tells about its devices.
pub enum Event {
    /// This device is connected over Bluetooth and may move to the network.
    Wanted(Address, String),
    /// Only Bluetooth is left, or nothing at all.
    Gone(Address),
    /// Whether a device is in use. Searching meanwhile would make it stutter.
    Busy(bool),
}

struct Wait {
    name: String,
    at: Instant,
    failures: u32,
    /// Why it last failed, to say it only when it changes.
    reason: String,
}

/// Connects devices over the network, one after the other. With `only` there is
/// no Bluetooth keyboard to fall back to, so it never stops trying.
pub async fn upgrade(
    connector: &mut Connector,
    only: bool,
    mut events: mpsc::UnboundedReceiver<Event>,
    ready: mpsc::UnboundedSender<(Address, Feature)>,
) -> Result<()> {
    let credentials = match Credentials::load() {
        Ok(Some(credentials)) => credentials,
        other => {
            let reason = other.err().map(|error| format!(" ({error:#})")).unwrap_or_default();
            info!("staying on Bluetooth: sign in with `galaxy-control login` to use the network as well{reason}");
            return std::future::pending().await;
        }
    };
    let mut waiting: BTreeMap<Address, Wait> = BTreeMap::new();
    let mut announced = !only;
    let mut active: BTreeSet<Address> = BTreeSet::new();
    let busy = Cell::new(false);
    let note = |event, waiting: &mut BTreeMap<_, _>, active: &mut BTreeSet<_>| match event {
        Event::Wanted(address, name) => {
            active.remove(&address);
            waiting.insert(address, Wait { name, at: Instant::now(), failures: 0, reason: String::new() });
        }
        Event::Gone(address) => {
            active.remove(&address);
            waiting.remove(&address);
        }
        Event::Busy(now) => busy.set(now),
    };
    loop {
        if waiting.is_empty() && active.is_empty() {
            connector.close().await;
        }
        let Some(at) = waiting.values().map(|wait| wait.at).min().filter(|_| !busy.get()) else {
            let Some(event) = events.recv().await else { bail!("Bluetooth stopped") };
            note(event, &mut waiting, &mut active);
            continue;
        };
        tokio::select! {
            event = events.recv() => {
                let Some(event) = event else { bail!("Bluetooth stopped") };
                note(event, &mut waiting, &mut active);
                continue;
            }
            () = sleep_until(at) => {}
        }
        let now = Instant::now();
        let mut due: Vec<(Address, &DeviceInfo)> = Vec::new();
        waiting.retain(|address, wait| {
            if wait.at > now {
                return true;
            }
            let device = credentials.devices.iter().filter(|d| capable(d)).find(|d| {
                address_bytes(&d.bt_address).is_ok_and(|a| a == address.0)
                    || d.device_name.eq_ignore_ascii_case(&wait.name)
            });
            if device.is_none() {
                info!("{} stays on Bluetooth, because it is not on your Samsung account", wait.name);
            }
            due.extend(device.map(|device| (*address, device)));
            device.is_some()
        });
        if due.is_empty() {
            continue;
        }
        // Look for all of them at once, since some may be far away.
        let devices: Vec<_> = due.iter().map(|(_, device)| *device).collect();
        if !std::mem::replace(&mut announced, true) {
            let names: Vec<_> = devices.iter().map(|device| device.device_name.as_str()).collect();
            info!("looking for {} over Bluetooth", names.join(" and "));
        }
        let found = tokio::select! {
            found = connector.search(&credentials, &devices) => found,
            event = events.recv() => {
                let Some(event) = event else { bail!("Bluetooth stopped") };
                note(event, &mut waiting, &mut active);
                continue;
            }
        };
        let found = match found {
            Ok(found) => found,
            Err(error) => {
                for (address, _) in due {
                    fail(&mut waiting, address, only, &error);
                }
                continue;
            }
        };
        let (address, device) = due[found.index];
        // Opening a hotspot would cut off a device that uses the network
        // already, and others may be on this network, so let each try that first.
        let allowed = connector.settings.hotspot;
        let tried = waiting.iter().all(|(a, w)| *a == address || w.failures > 0);
        connector.settings.hotspot = allowed && active.is_empty() && tried;
        let withheld = allowed && !connector.settings.hotspot;
        let result = {
            let mut attempt = std::pin::pin!(connector.connect(&credentials, device, &found));
            loop {
                tokio::select! {
                    result = &mut attempt => break Some(result),
                    event = events.recv() => {
                        let Some(event) = event else { bail!("Bluetooth stopped") };
                        note(event, &mut waiting, &mut active);
                        if !waiting.contains_key(&address) {
                            break None;
                        }
                    }
                }
            }
        };
        // Unless it turned out not to help.
        connector.settings.hotspot |= withheld;
        match result {
            Some(Ok(feature)) => {
                waiting.remove(&address);
                active.insert(address);
                if ready.send((address, feature)).is_err() {
                    bail!("Bluetooth stopped");
                }
            }
            Some(Err(error)) => {
                fail(&mut waiting, address, only, &error);
                if withheld && needs_network(&error) {
                    // The next try may open a hotspot.
                    waiting.entry(address).and_modify(|wait| wait.at = Instant::now() + Duration::from_secs(3));
                }
            }
            None => {}
        }
    }
}

/// Notes why a device could not be connected, and when to try again.
fn fail(waiting: &mut BTreeMap<Address, Wait>, address: Address, only: bool, error: &anyhow::Error) {
    let Some(wait) = waiting.get_mut(&address) else { return };
    wait.failures += 1;
    let reason = format!("{error:#}");
    // Searching again is all it takes for a device that was away.
    let away = reason == NOT_FOUND;
    let pause = match wait.failures {
        _ if only && away => 2,
        // A device often answers the second or third time.
        failures @ 1..=3 if only => 2 * u64::from(failures),
        failures => 15 * u64::from(failures.min(4)),
    };
    wait.at = Instant::now() + Duration::from_secs(pause);
    if wait.reason == reason && !(only && wait.failures.is_multiple_of(5)) {
        debug!("{}: {reason}", wait.name);
    } else if only {
        info!("{} is not connected yet: {reason}", wait.name);
    } else {
        info!("{} stays on Bluetooth for now: {reason}", wait.name);
    }
    wait.reason = reason;
    if !only && wait.failures == ATTEMPTS {
        waiting.remove(&address);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaves_out_watches_and_tvs() {
        let device = |model: &str| DeviceInfo {
            bt_address: "AA:BB:CC:DD:EE:FF".into(),
            device_name: String::new(),
            device_type: String::new(),
            device_model: model.into(),
        };
        assert!(["SM-F966U", "SM-X528U", "sm-s901u"].iter().all(|m| capable(&device(m))));
        assert!(!["SM-L500", "SM-R630", "QN65Q80", ""].iter().any(|m| capable(&device(m))));
    }
}
