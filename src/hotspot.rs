//! Opens a Wi-Fi hotspot on this PC through NetworkManager, and closes it again.

use std::process::Stdio;

use anyhow::{Context, Result, bail};
use qrcode::QrCode;
use qrcode::render::unicode::Dense1x2;
use rand::Rng;
use tokio::process::Command;
use tracing::{info, warn};

use crate::feature::Offer;
use crate::network::Network;

/// The name of the connection in NetworkManager.
const NAME: &str = "galaxy-control";

pub struct Hotspot {
    pub interface: String,
    pub ssid: String,
    pub password: String,
    /// The connection to return to.
    previous: Option<String>,
}

async fn nmcli(arguments: &[&str]) -> Result<String> {
    let output = Command::new("nmcli")
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .await
        .context("run nmcli; the hotspot needs NetworkManager")?;
    if !output.status.success() {
        bail!("NetworkManager: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim_end().to_string())
}

/// The first Wi-Fi interface in `nmcli device` output, and its connection if it has one.
fn wifi(devices: &str) -> Option<(String, Option<String>)> {
    devices.lines().find_map(|line| {
        let mut fields = line.splitn(4, ':');
        let (device, kind, _state, id) = (fields.next()?, fields.next()?, fields.next()?, fields.next()?);
        (kind == "wifi").then(|| (device.to_string(), Some(id.to_string()).filter(|id| !id.is_empty() && id != "--")))
    })
}

fn random_password() -> String {
    // Without characters that look alike, since it may have to be typed.
    const LETTERS: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
    let mut random = rand::rngs::OsRng;
    (0..14).map(|_| char::from(LETTERS[random.gen_range(0..LETTERS.len())])).collect()
}

/// The hotspot's name and password as phones' cameras read them.
fn wifi_code(ssid: &str, password: &str) -> String {
    let escape = |text: &str| {
        text.chars().fold(String::new(), |mut out, c| {
            if r#"\;,":"#.contains(c) {
                out.push('\\');
            }
            out.push(c);
            out
        })
    };
    format!("WIFI:T:WPA;S:{};P:{};;", escape(ssid), escape(password))
}

impl Hotspot {
    /// Sets the hotspot up without opening it yet.
    pub async fn prepare() -> Result<Self> {
        let devices = nmcli(&["-t", "-e", "no", "-f", "DEVICE,TYPE,STATE,CON-UUID", "device", "status"]).await;
        let devices = match devices {
            Ok(devices) => devices,
            // Older versions have no CON-UUID column there.
            Err(_) => nmcli(&["-t", "-e", "no", "-f", "DEVICE,TYPE,STATE,CONNECTION", "device", "status"]).await?,
        };
        let (interface, previous) = wifi(&devices).context("this PC has no Wi-Fi to open a hotspot with")?;
        if nmcli(&["connection", "show", NAME]).await.is_err() {
            Self::create(&interface).await?;
        }
        let read = async |field| nmcli(&["-s", "-g", field, "connection", "show", NAME]).await;
        let (ssid, password) = (read("802-11-wireless.ssid").await?, read("802-11-wireless-security.psk").await?);
        Ok(Self { interface, ssid, password, previous })
    }

    /// Opens it. While it runs, this PC's Wi-Fi has no other network.
    pub async fn open(&self) -> Result<()> {
        info!("opening the hotspot {}; this PC's own Wi-Fi pauses while it runs", self.ssid);
        nmcli(&["-w", "30", "connection", "up", NAME, "ifname", &self.interface])
            .await
            .context("could not open the hotspot (NetworkManager needs dnsmasq for it)")
            .map(drop)
    }

    /// What to tell the phone, so that it can join by itself.
    pub fn offer(&self) -> Offer {
        Offer { ssid: self.ssid.clone(), password: self.password.clone(), frequency: 2437 }
    }

    async fn create(interface: &str) -> Result<()> {
        let host = std::fs::read_to_string("/etc/hostname").unwrap_or_default();
        let ssid = format!("{}-galaxy", if host.trim().is_empty() { "linux" } else { host.trim() });
        let password = random_password();
        #[rustfmt::skip]
        let arguments = [
            "connection", "add", "type", "wifi", "con-name", NAME, "ifname", interface, "autoconnect", "no",
            "ssid", &ssid, "802-11-wireless.mode", "ap", "802-11-wireless.band", "bg", "802-11-wireless.channel", "6",
            // The phone recognises it by this address.
            "802-11-wireless.cloned-mac-address", "permanent",
            "wifi-sec.key-mgmt", "wpa-psk", "wifi-sec.proto", "rsn", "wifi-sec.pairwise", "ccmp",
            "wifi-sec.group", "ccmp", "wifi-sec.psk", &password,
            "ipv4.method", "shared", "ipv6.method", "disabled",
        ];
        nmcli(&arguments).await.context("prepare the hotspot").map(drop)
    }

    /// Shows a code that the phone's camera can join with.
    pub fn show_code(&self) {
        let Ok(code) = QrCode::new(wifi_code(&self.ssid, &self.password)) else { return };
        // Light on dark terminals: draw the light squares.
        let picture = code.render::<Dense1x2>().dark_color(Dense1x2::Light).light_color(Dense1x2::Dark).build();
        eprintln!("\n{picture}\nJoin the hotspot {} once: scan this with the camera, or use", self.ssid);
        eprintln!("the password {}. The phone remembers it.\n", self.password);
    }

    pub fn network(&self) -> Result<Network> {
        let mut network = Network::detect(Some(&self.interface))?;
        network.ssid = self.ssid.clone();
        network.bssid = network.mac.clone();
        Ok(network)
    }

    /// Closes the hotspot and goes back to the Wi-Fi from before.
    pub async fn stop(&self) {
        info!("closing the hotspot");
        let _ = nmcli(&["-w", "10", "connection", "down", NAME]).await;
        let Some(previous) = &self.previous else { return };
        if let Err(error) = nmcli(&["-w", "20", "connection", "up", previous]).await {
            warn!("could not go back to the previous Wi-Fi: {error:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_wifi() {
        let devices =
            "eth0:ethernet:unavailable:\nwlan0:wifi:connected:1234-5678\np2p-dev-wlan0:wifi-p2p:disconnected:";
        assert_eq!(wifi(devices), Some(("wlan0".into(), Some("1234-5678".into()))));
        assert_eq!(wifi("wlan0:wifi:disconnected:"), Some(("wlan0".into(), None)));
        assert_eq!(wifi("eth0:ethernet:connected:x"), None);
    }

    #[test]
    fn writes_the_code_for_cameras() {
        assert_eq!(wifi_code("a;b", r"p\w"), r"WIFI:T:WPA;S:a\;b;P:p\\w;;");
    }
}
