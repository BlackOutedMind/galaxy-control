//! Describes this PC's local network to the phone.

use std::net::Ipv4Addr;
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tracing::warn;

#[derive(Debug, Clone)]
pub struct Network {
    pub interface: String,
    pub ip: Ipv4Addr,
    pub mask: Ipv4Addr,
    pub mac: String,
    pub wifi: bool,
    pub ssid: String,
    pub bssid: String,
}

impl Network {
    /// Uses `interface`, or the one that carries the default route.
    pub fn detect(interface: Option<&str>) -> Result<Self> {
        let interface = match interface {
            Some(name) => name.to_string(),
            None => default_route(&std::fs::read_to_string("/proc/net/route")?)
                .context("no default network route; connect to the phone's network first")?,
        };
        let (ip, mask) = if_addrs::get_if_addrs()?
            .into_iter()
            .filter(|i| i.name == interface)
            .find_map(|i| match i.addr {
                if_addrs::IfAddr::V4(v4) => Some((v4.ip, v4.netmask)),
                _ => None,
            })
            .with_context(|| format!("{interface} has no IPv4 address"))?;
        let sys = format!("/sys/class/net/{interface}");
        let mac = std::fs::read_to_string(format!("{sys}/address")).unwrap_or_default();
        let wifi = std::path::Path::new(&format!("{sys}/wireless")).exists();
        let (ssid, bssid) = if wifi { access_point(&interface) } else { Default::default() };
        Ok(Self { ip, mask, mac: mac.trim().to_string(), wifi, ssid, bssid, interface })
    }

    /// Whether this PC can say which Wi-Fi it is on.
    pub fn is_identified(&self) -> bool {
        !self.ssid.is_empty() && !self.bssid.is_empty()
    }

    /// Makes devices on this network learn this PC's address, by asking for
    /// theirs. Samsung accepts a PC it can see this way even when it cannot tell
    /// that both are on the same Wi-Fi.
    pub async fn introduce(&self) -> Result<()> {
        let socket = tokio::net::UdpSocket::bind((self.ip, 0)).await?;
        let [a, b, c, own] = self.ip.octets();
        for last in (1..255).filter(|last| *last != own) {
            let neighbour = Ipv4Addr::new(a, b, c, last);
            if u32::from(neighbour) & u32::from(self.mask) == u32::from(self.ip) & u32::from(self.mask) {
                // The discard port: only the question for the address matters.
                let _ = socket.send_to(&[0], (neighbour, 9)).await;
            }
            if last % 32 == 0 {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        Ok(())
    }

    /// Whether traffic to `ip` has to leave through this interface.
    pub fn is_remote(ip: Ipv4Addr) -> bool {
        !if_addrs::get_if_addrs().is_ok_and(|all| all.iter().any(|i| i.ip() == ip))
    }

    pub fn to_json(&self, command_port: u16) -> Value {
        // Samsung compares SUBNET as the network address, not the mask.
        let subnet = Ipv4Addr::from(u32::from(self.ip) & u32::from(self.mask));
        json!({
            "TYPE": if self.wifi { "wlan" } else { "ethernet" },
            "ID": if self.wifi { &self.bssid } else { &self.mac },
            "IP": self.ip.to_string(),
            "LPT": command_port,
            // Android quotes the names of networks, and Samsung compares them so.
            "SSID": if self.ssid.is_empty() { String::new() } else { format!("\"{}\"", self.ssid) },
            "SUBNET": subnet.to_string(),
            "MASK": self.mask.to_string(),
            "MAC": self.mac,
            "FRQ": 0,
        })
    }
}

fn default_route(table: &str) -> Option<String> {
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            let metric: u32 = f.get(6)?.parse().ok()?;
            (f[1] == "00000000").then(|| (metric, f[0].to_string()))
        })
        .min()
        .map(|(_, name)| name)
}

/// Name and address of the access point. Not every PC has `iw`, or NetworkManager.
fn access_point(interface: &str) -> (String, String) {
    let link = iw_link(interface);
    let found = (field(&link, "SSID: "), field(&link, "Connected to "));
    if !found.1.is_empty() {
        return found;
    }
    let output = Command::new("nmcli")
        .args(["-m", "multiline", "-t", "-e", "no", "-f", "IN-USE,BSSID,SSID"])
        .args(["device", "wifi", "list", "ifname", interface, "--rescan", "no"])
        .output();
    let found = output.ok().and_then(|o| in_use(&String::from_utf8_lossy(&o.stdout)));
    if found.is_none() {
        warn!("could not tell which Wi-Fi this PC is on; install `iw` if the device finds no common network");
    }
    found.unwrap_or_default()
}

/// The access point marked as in use in `nmcli`'s list.
fn in_use(list: &str) -> Option<(String, String)> {
    let lines: Vec<_> = list.lines().filter_map(|line| line.split_once(':')).collect();
    let entry = lines.chunks(3).find(|entry| entry[0] == ("IN-USE", "*"))?;
    Some((entry.get(2)?.1.to_string(), entry.get(1)?.1.to_lowercase()))
}

fn iw_link(interface: &str) -> String {
    Command::new("iw")
        .args(["dev", interface, "link"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

fn field(text: &str, prefix: &str) -> String {
    text.lines()
        .find_map(|l| l.trim().strip_prefix(prefix))
        .map(|v| v.split(" (on ").next().unwrap_or(v).to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_preferred_default_route() {
        let table = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\n\
            wlan0\t00000000\t0101A8C0\t0003\t0\t0\t600\t00000000\n\
            eth0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\n\
            docker0\t000011AC\t00000000\t0001\t0\t0\t0\t0000FFFF\n";
        assert_eq!(default_route(table).as_deref(), Some("eth0"));
    }

    #[test]
    fn reads_the_access_point_from_nmcli() {
        let list = "IN-USE: \nBSSID:11:22:33:44:55:66\nSSID:Other\nIN-USE:*\nBSSID:AA:BB:CC:DD:EE:FF\nSSID:My: Home\n";
        assert_eq!(in_use(list), Some(("My: Home".into(), "aa:bb:cc:dd:ee:ff".into())));
        assert_eq!(in_use(""), None);
    }

    #[test]
    fn describes_wifi() {
        let link = "Connected to aa:bb:cc:dd:ee:ff (on wlan0)\n\tSSID: Home (on top)\n";
        assert_eq!(field(link, "Connected to "), "aa:bb:cc:dd:ee:ff");
        let network = Network {
            interface: "eth0".into(),
            ip: Ipv4Addr::new(192, 168, 1, 77),
            mask: Ipv4Addr::new(255, 255, 255, 0),
            mac: "02:00:00:00:00:01".into(),
            wifi: false,
            ssid: String::new(),
            bssid: String::new(),
        };
        let value = network.to_json(5);
        assert_eq!(value["SUBNET"], "192.168.1.0");
        assert_eq!(value["ID"], "02:00:00:00:00:01");
        assert_eq!(value["TYPE"], "ethernet");
    }
}
