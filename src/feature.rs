//! Opens a Samsung feature session (app ID 1, Multi Control) over Wi-Fi.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;

use aes::Aes256;
use anyhow::{Context, Result, anyhow, bail, ensure};
use cbc::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
use prost::Message;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::{TcpListener, TcpSocket, TcpStream, UdpSocket};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tracing::{debug, info, warn};

use crate::auth::handshake::AuthHandshake;
use crate::link::{self, CommandLink, HANDLER_APPS, Identity, REQUEST, RESPONSE, Transport, Wire, command};
use crate::network::Network;
use crate::protocol::command::{McfCommand, McfPacket, decrypt, encrypt};

pub const MULTI_CONTROL: u8 = 1;
/// Packet types inside a feature connection.
const HELLO: u64 = 3;
const ACK: u64 = 4;
const FINISH: u64 = 5;
const DATA: u64 = 11;
/// Movement over UDP, everything else over TCP.
const TRAFFIC_MIXED: u64 = 1102;
const TCP_CHUNK: usize = 64 * 1024;

pub struct Options {
    pub identity: Identity,
    pub network: Network,
    /// Ports the phone may connect back to; 0 picks any free port.
    pub feature_port: u16,
    pub command_port: u16,
    /// A hotspot of this PC that the phone may join.
    pub offer: Option<Offer>,
    /// Send movement over TCP too, for networks that lose UDP.
    pub reliable: bool,
}

pub struct Offer {
    pub ssid: String,
    pub password: String,
    /// In MHz.
    pub frequency: u32,
}

impl Offer {
    fn to_json(&self) -> Value {
        json!({"TYPE": "swlan", "SSID": self.ssid, "PW": self.password, "STYPE": "psk", "FRQ": self.frequency})
    }

    /// Hands the hotspot to the phone's Wi-Fi settings, so that it joins at once.
    fn profile(&self, bssid: &str, peer: [u8; 6]) -> Vec<u8> {
        let networks = json!([{
            "type": 1, "ssid": format!("\"{}\"", self.ssid), "securetype": "psk", "password": self.password,
            "hiddenssid": false, "randommac": 0, "autojoin": true, "force": true,
            "target": [colon_address(peer).to_lowercase()], "bssid": bssid,
        }]);
        let message = json!({
            "APP_ID": 33, "TYPE": 2, "PACKAGE": "android",
            "ACTION": "com.samsung.android.server.wifi.share.WIFI_PROFILE",
            "EXTRA": networks.to_string(),
        })
        .to_string();
        let mut out = vec![SIMPLE_MESSAGE, 0];
        prost::encoding::encode_varint(message.len() as u64, &mut out);
        out.extend(message.into_bytes());
        out
    }
}

/// Message type for announcements that get no answer.
const EVENT: u64 = 3;
/// How often to look for the phone on the hotspot, twice a second.
const JOIN_CHECKS: u32 = 80;
/// Marks a message for a part of Android, here its Wi-Fi settings.
const SIMPLE_MESSAGE: u8 = 30;

/// Whether the kernel's table of neighbours holds a complete entry for `interface`.
fn on_network(table: &str, interface: &str) -> bool {
    table.lines().skip(1).any(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let flags = fields.get(2).and_then(|f| u32::from_str_radix(f.trim_start_matches("0x"), 16).ok());
        fields.last() == Some(&interface) && flags.is_some_and(|flags| flags & 2 != 0)
    })
}

/// Opens `port`, or any other when another device uses it already.
async fn listen(ip: Ipv4Addr, port: u16) -> Result<TcpListener> {
    match TcpListener::bind((ip, port)).await {
        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => Ok(TcpListener::bind((ip, 0)).await?),
        other => Ok(other?),
    }
}

/// The phone's answer when it will not connect.
#[derive(Debug)]
pub struct Refused(pub u8);

impl Refused {
    /// Whether being on one network would help.
    pub fn needs_network(&self) -> bool {
        matches!(self.0, 5 | 6)
    }
}

impl std::error::Error for Refused {}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("the phone refused: ")?;
        f.write_str(match self.0 {
            2 => "Multi control is off or unavailable",
            3 => "it is busy",
            4 => "the feature is not ready",
            5 => "it has no usable network",
            6 => "the PC and phone are on different networks",
            7 => "it could not find this PC",
            8 => "it is already connected",
            9 => "another device is connected",
            10 => "the network is restricted",
            13 => "Samsung's app needs the location permission",
            _ => "no connection available",
        })
    }
}

/// A connected feature. Dropping it closes everything.
pub struct Feature {
    /// This PC's address as the phone knows it.
    pub own_address: String,
    /// The device's address on the network.
    pub peer: Ipv4Addr,
    /// The network interface it is reached through.
    pub interface: String,
    pub sender: Sender,
    /// Decrypted data from the phone. An error means the session has ended.
    pub incoming: mpsc::Receiver<Result<Vec<u8>>>,
    _tasks: JoinSet<()>,
}

pub struct Sender {
    key: [u8; 32],
    iv: [u8; 16],
    sequence: u64,
    tcp: mpsc::Sender<McfPacket>,
    udp: Option<UdpSocket>,
}

impl Sender {
    fn packet(&mut self, data: &[u8]) -> McfPacket {
        self.sequence = self.sequence % 127 + 1;
        McfPacket {
            handler: DATA,
            sequence: self.sequence,
            payload: seal_fixed(&self.key, &self.iv, data),
            ..Default::default()
        }
    }

    pub async fn send(&mut self, data: &[u8]) -> Result<()> {
        let packet = self.packet(data);
        link::send(&self.tcp, packet).await
    }

    /// Sends pointer movement by UDP, or by TCP when that is unavailable.
    /// Returns whether it was TCP.
    pub async fn send_fast(&mut self, data: &[u8]) -> Result<bool> {
        let packet = self.packet(data);
        if let Some(udp) = &self.udp
            && udp.try_send(&packet.encode_to_vec()).is_ok()
        {
            return Ok(false);
        }
        link::send(&self.tcp, packet).await?;
        Ok(true)
    }

    pub fn uses_udp(&self) -> bool {
        self.udp.is_some()
    }
}

/// The key for one feature, derived from the command channel's key.
pub fn app_key(session_key: &[u8; 32], app: u8) -> [u8; 32] {
    let mut material = *session_key;
    material[0] = material[0].wrapping_add(app);
    Sha256::digest(material).into()
}

pub fn seal_fixed(key: &[u8; 32], iv: &[u8; 16], data: &[u8]) -> Vec<u8> {
    cbc::Encryptor::<Aes256>::new(key.into(), iv.into()).encrypt_padded_vec_mut::<Pkcs7>(data)
}

pub fn open_fixed(key: &[u8; 32], iv: &[u8; 16], data: &[u8]) -> Result<Vec<u8>> {
    cbc::Decryptor::<Aes256>::new(key.into(), iv.into())
        .decrypt_padded_vec_mut::<Pkcs7>(data)
        .map_err(|_| anyhow!("could not decrypt data from the phone"))
}

impl Feature {
    /// Hands over what the phone sends, so that several connections can be read together.
    pub fn take_incoming(&mut self) -> mpsc::Receiver<Result<Vec<u8>>> {
        std::mem::replace(&mut self.incoming, mpsc::channel(1).1)
    }
}

/// Signs in over `stream` (the Bluetooth channel) and opens Multi Control.
pub async fn open(mut stream: impl Transport, mtu: usize, options: &Options) -> Result<Feature> {
    let me = &options.identity;
    let session_key = AuthHandshake::new(me.account_key, me.address, me.revision)?
        .authenticate(&mut stream, Duration::from_secs(12))
        .await
        .context("sign-in handshake with the phone")?;
    let mut link = CommandLink::new(Wire::new(stream, mtu), session_key, me.clone());
    link.hello().await?;
    info!("signed in to the phone over Bluetooth");

    let key = app_key(&session_key, MULTI_CONTROL);
    let ip = options.network.ip;
    let features = listen(ip, options.feature_port).await.context("open the feature port")?;
    let commands = listen(ip, options.command_port).await.context("open the command port")?;
    let request = json!({
        "ID": colon_address(me.address),
        "IP": "",
        "PT": features.local_addr()?.port(),
        "SKCF": false,
        "ARRAY": [options.network.to_json(commands.local_addr()?.port())],
        "NET_ARRAY": options.offer.iter().map(Offer::to_json).collect::<Vec<_>>(),
    });

    let (events, incoming) = mpsc::channel(256);
    let mut tasks = JoinSet::new();
    tasks.spawn(accept_commands(commands, me.clone(), events.clone()));
    tasks.spawn(accept_features(features, key, events.clone()));

    let mut payload = vec![MULTI_CONTROL, 12, 30, 21];
    payload.extend(request.to_string().into_bytes());
    link.send(HANDLER_APPS, command(1, REQUEST, payload)).await?;
    // Joining a hotspot takes the phone a while.
    let patience = Duration::from_secs(if options.offer.is_some() { 60 } else { 30 });
    let endpoint = timeout(patience, async {
        // Counts checks for the phone on the hotspot while it is joining.
        let mut joining: Option<u32> = None;
        loop {
            let reply = tokio::select! {
                reply = link.next() => reply?,
                () = tokio::time::sleep(Duration::from_millis(500)), if joining.is_some() => {
                    let checks = joining.unwrap_or(0);
                    let table = std::fs::read_to_string("/proc/net/arp").unwrap_or_default();
                    joining = Some(checks + 1);
                    if checks >= JOIN_CHECKS || on_network(&table, &options.network.interface) {
                        joining = None;
                        let mut answer = vec![MULTI_CONTROL];
                        answer.extend(json!({"IP": ip.to_string()}).to_string().into_bytes());
                        link.send(HANDLER_APPS, command(5, RESPONSE, answer)).await?;
                    }
                    continue;
                }
            };
            if is_end(&reply) {
                bail!("the phone ended the session");
            }
            if reply.command_id == 1 && reply.msg_type == RESPONSE && reply.payload.first() == Some(&MULTI_CONTROL) {
                return endpoint(&reply.payload);
            }
            if let Some(offer) = &options.offer
                && reply.command_id == 5
                && reply.msg_type == REQUEST
            {
                info!("the phone is joining the hotspot");
                let profile = offer.profile(&options.network.bssid, me.peer);
                link.send(HANDLER_APPS, command(3, EVENT, profile)).await?;
                // It expects our address once it is on the hotspot.
                joining = Some(0);
            }
        }
    })
    .await
    .context("the phone did not answer; check that Multi control is on and look for a prompt on its screen")??;

    // The command channel must stay open, and be answered, for the whole session.
    let ended = events.clone();
    tasks.spawn(async move {
        let error = loop {
            match link.next().await {
                Ok(command) if is_end(&command) => break anyhow!("the phone ended the session"),
                Ok(_) => {}
                Err(error) => break error.context("Bluetooth connection lost"),
            }
        };
        let _ = ended.send(Err(error)).await;
    });

    let stream = timeout(Duration::from_secs(10), dial_out(&options.network, endpoint))
        .await
        .context("connecting to the phone over Wi-Fi timed out")??;
    stream.set_nodelay(true)?;
    let udp = UdpSocket::bind((ip, 0)).await?;
    // Marks movement as urgent, so Wi-Fi sends it ahead of bulk traffic.
    let _ = udp.set_tos_v4(0xC0);
    let mut reliable = options.reliable;
    if Network::is_remote(*endpoint.ip())
        && let Err(error) = udp.bind_device(Some(options.network.interface.as_bytes()))
    {
        // Movement could leave another way than the rest, and get lost unnoticed.
        debug!("could not choose {} for movement, so it goes by TCP: {error}", options.network.interface);
        reliable = true;
    }
    let mut wire = Wire::new(stream, TCP_CHUNK);
    let (iv, udp_port) = timeout(Duration::from_secs(12), dial(&mut wire, &key, udp.local_addr()?.port()))
        .await
        .context("the feature handshake timed out")??;
    let udp = match udp_port {
        Some(port) if !reliable => {
            udp.connect((*endpoint.ip(), port)).await?;
            Some(udp)
        }
        _ => None,
    };
    let sender = Sender { key, iv, sequence: 0, tcp: wire.tx.clone(), udp };
    tasks.spawn(async move {
        let error = pump(&mut wire, &key, &iv, &events).await;
        let _ = events.send(Err(error)).await;
    });
    Ok(Feature {
        own_address: colon_address(me.address),
        peer: *endpoint.ip(),
        interface: options.network.interface.clone(),
        sender,
        incoming,
        _tasks: tasks,
    })
}

fn is_end(command: &McfCommand) -> bool {
    command.command_id == 2 && command.payload.first() == Some(&MULTI_CONTROL)
}

/// Connects to the phone through the shared network, even when a VPN such as
/// Tailscale claims its address.
async fn dial_out(network: &Network, endpoint: SocketAddrV4) -> Result<TcpStream> {
    let socket = TcpSocket::new_v4()?;
    if Network::is_remote(*endpoint.ip())
        && let Err(error) = socket.bind_device(Some(network.interface.as_bytes()))
    {
        debug!("could not choose {}: {error}", network.interface);
    }
    Ok(socket.connect(endpoint.into()).await?)
}

fn endpoint(payload: &[u8]) -> Result<SocketAddrV4> {
    ensure!(payload.len() >= 3 && payload[1] == 12, "unexpected answer from the phone");
    if payload[2] != 1 {
        bail!(Refused(payload[2]));
    }
    let body: Value = serde_json::from_slice(&payload[3..])?;
    let ip: Ipv4Addr = body["IP"].as_str().unwrap_or("").parse().context("the phone sent no address")?;
    let port = port(&body["PT"]).context("the phone sent no port")?;
    Ok(SocketAddrV4::new(ip, port))
}

fn port(value: &Value) -> Option<u16> {
    value.as_u64().and_then(|p| u16::try_from(p).ok()).filter(|p| *p != 0)
}

/// Receives feature data until the connection fails, and returns why.
async fn pump(wire: &mut Wire, key: &[u8; 32], iv: &[u8; 16], events: &mpsc::Sender<Result<Vec<u8>>>) -> anyhow::Error {
    loop {
        let data = match wire.receive().await {
            Ok(packet) if packet.handler == DATA => open_fixed(key, iv, &packet.payload),
            Ok(packet) => {
                debug!("ignoring feature packet type {}", packet.handler);
                continue;
            }
            Err(error) => Err(error.context("Wi-Fi connection lost")),
        };
        match data {
            Ok(data) => {
                if events.send(Ok(data)).await.is_err() {
                    return anyhow!("session closed");
                }
            }
            Err(error) => return error,
        }
    }
}

async fn send_auth(wire: &Wire, key: &[u8; 32], kind: u64, body: Value) -> Result<()> {
    let payload = encrypt(key, body.to_string().as_bytes())?;
    wire.send(McfPacket { handler: kind, payload, ..Default::default() }).await
}

async fn receive_auth(wire: &mut Wire, key: &[u8; 32], kind: u64) -> Result<Value> {
    let packet = wire.receive().await?;
    ensure!(packet.handler == kind, "unexpected feature handshake packet {}", packet.handler);
    Ok(serde_json::from_slice(&decrypt(key, &packet.payload)?)?)
}

fn nonce(body: &Value) -> Result<[u8; 16]> {
    hex::decode(body["NE"].as_str().unwrap_or(""))
        .ok()
        .and_then(|n| n.try_into().ok())
        .context("the phone sent a bad nonce")
}

fn proves(body: &Value, nonce: &[u8; 16]) -> bool {
    hex::decode(body["HNE"].as_str().unwrap_or("")).is_ok_and(|h| h[..] == Sha256::digest(nonce)[..])
}

/// Handshake on a connection we opened. Returns the data IV and the phone's UDP port.
async fn dial(wire: &mut Wire, key: &[u8; 32], udp_port: u16) -> Result<([u8; 16], Option<u16>)> {
    let theirs = nonce(&receive_auth(wire, key, HELLO).await?)?;
    let ours: [u8; 16] = rand::random();
    let ack = json!({
        "NE": hex::encode_upper(ours),
        "HNE": hex::encode_upper(Sha256::digest(theirs)),
        "LUP": udp_port, "TT": TRAFFIC_MIXED, "DT": DATA, "ET": 0, "ST": 21,
    });
    send_auth(wire, key, ACK, ack).await?;
    let finish = receive_auth(wire, key, FINISH).await?;
    ensure!(proves(&finish, &ours), "the phone's proof does not match");
    ensure!(
        finish["TT"] == TRAFFIC_MIXED && finish["DT"] == DATA && matches!(finish["ET"].as_u64(), Some(0 | 1)),
        "the phone chose an unsupported mode"
    );
    Ok((ours, port(&finish["LUP"])))
}

/// The same handshake on a connection the phone opened. Returns the data IV.
async fn answer(wire: &mut Wire, key: &[u8; 32]) -> Result<[u8; 16]> {
    let ours: [u8; 16] = rand::random();
    send_auth(wire, key, HELLO, json!({"NE": hex::encode_upper(ours)})).await?;
    let ack = receive_auth(wire, key, ACK).await?;
    let theirs = nonce(&ack)?;
    ensure!(proves(&ack, &ours), "the phone's proof does not match");
    ensure!(
        matches!(ack["TT"].as_u64(), Some(1100..=1102))
            && ack["DT"] == DATA
            && matches!(ack["ET"].as_u64(), Some(0 | 1)),
        "the phone chose an unsupported mode"
    );
    let finish = json!({
        "HNE": hex::encode_upper(Sha256::digest(theirs)),
        "LUP": 0, "TT": ack["TT"], "DT": DATA, "ET": 0, "ST": 21,
    });
    send_auth(wire, key, FINISH, finish).await?;
    Ok(theirs)
}

/// Feature connections the phone opens to us; what they carry joins the main stream.
async fn accept_features(listener: TcpListener, key: [u8; 32], events: mpsc::Sender<Result<Vec<u8>>>) {
    serve(listener, 4, move |stream| {
        let events = events.clone();
        async move {
            let mut wire = Wire::new(stream, TCP_CHUNK);
            let iv = timeout(Duration::from_secs(12), answer(&mut wire, &key)).await??;
            Err(pump(&mut wire, &key, &iv, &events).await)
        }
    })
    .await;
}

/// Command connections the phone opens to us over Wi-Fi.
async fn accept_commands(listener: TcpListener, identity: Identity, events: mpsc::Sender<Result<Vec<u8>>>) {
    serve(listener, 3, move |stream| {
        let (identity, events) = (identity.clone(), events.clone());
        async move {
            let mut wire = Wire::new(stream, TCP_CHUNK);
            let key = link::accept(&mut wire, &identity).await?;
            info!("the phone opened a command channel over Wi-Fi");
            let mut link = CommandLink::new(wire, key, identity);
            loop {
                if is_end(&link.next().await?) {
                    let _ = events.send(Err(anyhow!("the phone ended the session"))).await;
                }
            }
        }
    })
    .await;
}

/// Accepts at most `limit` connections at a time. One failing does not end the session.
async fn serve<F, Fut>(listener: TcpListener, limit: usize, handle: F)
where
    F: Fn(TcpStream) -> Fut,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    let slots = Arc::new(Semaphore::new(limit));
    let mut tasks = JoinSet::new();
    loop {
        let Ok(slot) = slots.clone().acquire_owned().await else { return };
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(error) => {
                warn!("could not accept a connection: {error}");
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let work = handle(stream);
        tasks.spawn(async move {
            let _slot = slot;
            if let Err(error) = work.await {
                debug!("connection from the phone closed: {error:#}");
            }
        });
        while tasks.try_join_next().is_some() {}
    }
}

pub fn colon_address(address: [u8; 6]) -> String {
    address.map(|b| format!("{b:02X}")).join(":")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_a_device_on_the_hotspot() {
        let table = "IP address HW type Flags HW address Mask Device\n\
            10.42.0.7 0x1 0x0 00:00:00:00:00:00 * wlan0\n10.0.0.1 0x1 0x2 02:00:00:00:00:09 * eth0\n";
        assert!(!on_network(table, "wlan0") && on_network(table, "eth0"));
    }
}
