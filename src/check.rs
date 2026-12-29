//! Tells which step keeps devices from connecting, without printing addresses.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::time::timeout;

use crate::advert::Reject;
use crate::auth::Credentials;
use crate::bluetooth::{self, Heard};
use crate::connect::{address_bytes, capable};
use crate::network::Network;

const LISTEN: Duration = Duration::from_secs(30);

/// What was heard from other devices.
#[derive(Default)]
struct Tally {
    /// Adverts from other makers.
    others: usize,
    /// Senders of Samsung adverts, by what those are and how long.
    samsung: BTreeMap<(&'static str, usize), BTreeSet<bluer::Address>>,
    /// Devices of the account, and whether they can be connected to.
    known: BTreeMap<String, bool>,
}

impl Tally {
    fn add(&mut self, heard: Option<Heard>, devices: &[(String, [u8; 6])]) {
        let Some(heard) = heard else {
            self.others += 1;
            return;
        };
        let kind = match &heard.advert {
            Err(Reject::Other) => "another kind of Samsung advert",
            Err(Reject::Account) => "Samsung, but not recognised as this account",
            Err(Reject::Damaged) => "this account, but not readable",
            Ok(advert) if advert.psm.is_none() => "this account, without a channel",
            Ok(advert) if advert.address_hint.is_empty() => "this account, with a channel but no sender",
            Ok(_) => "this account, with a channel and a sender",
        };
        self.samsung.entry((kind, heard.length)).or_default().insert(heard.address);
        if let Ok(advert) = heard.advert {
            let name = devices.iter().find(|(_, a)| advert.is_from(*a) || heard.address.0 == *a).map(|(n, _)| n);
            let name = name.cloned().unwrap_or_else(|| "a device that is not in the list".into());
            *self.known.entry(name).or_default() |= advert.psm.is_some();
        }
    }
}

pub async fn run(adapter: &str, interface: Option<&str>, credentials: &Credentials) -> Result<()> {
    let devices: Vec<(String, [u8; 6])> = credentials
        .devices
        .iter()
        .filter(|device| capable(device))
        .filter_map(|device| Some((device.device_name.clone(), address_bytes(&device.bt_address).ok()?)))
        .collect();
    println!("Account: signed in, {} phones or tablets", devices.len());
    match Network::detect(interface) {
        Ok(network) if !network.wifi => println!("Network: {} (cable)", network.interface),
        Ok(network) if network.is_identified() => println!("Network: {} (Wi-Fi, recognised)", network.interface),
        Ok(network) => println!("Network: {} (Wi-Fi, but its name could not be read)", network.interface),
        Err(error) => println!("Network: {error:#}"),
    }
    let adapter = bluer::Session::new().await.context("reach the Bluetooth service")?.adapter(adapter)?;
    bluetooth::power_on(&adapter).await?;
    println!("Bluetooth: on");
    println!("Listening for {} seconds; keep the phone or tablet unlocked and near...", LISTEN.as_secs());
    let fingerprint = hex::decode(&credentials.user_fingerprint).context("the stored sign-in is damaged")?;
    let mut tally = Tally::default();
    let listening = bluetooth::listen(&adapter, &fingerprint, |heard| {
        tally.add(heard, &devices);
        None::<()>
    });
    if let Ok(Err(error)) = timeout(LISTEN, listening).await {
        println!("Bluetooth stopped: {error:#}");
    }
    println!("Heard: {} adverts from other makers", tally.others);
    for ((kind, length), senders) in &tally.samsung {
        println!("Heard: {kind} ({length} bytes, {} senders)", senders.len());
    }
    for (name, _) in &devices {
        let state = match tally.known.get(name) {
            Some(true) => "found, and it can be connected to",
            Some(false) => "found, but it offers no channel",
            None => "not found",
        };
        println!("{name}: {state}");
    }
    Ok(())
}
