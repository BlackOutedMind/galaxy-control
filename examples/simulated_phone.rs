//! A stand-in for a phone's Multi Control on a Bluetooth adapter, to try the
//! whole program between two emulated ones. It also writes a made-up sign-in
//! for the PC's side to `GALAXY_CONTROL_CONFIG_DIR`.
//!
//! Usage: simulated_phone ADAPTER PC_ADDRESS NAME [JOIN_COMMAND]
//!
//! With a join command it is on another network until it is offered a hotspot.
//! The command gets the name and password, and prints the phone's new address.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use bluer::AddressType;
use bluer::adv::{Advertisement, Type};
use bluer::l2cap::{SocketAddr, StreamListener};
use galaxy_control::auth::{Credentials, DeviceInfo};
use galaxy_control::connect::address_bytes;
use galaxy_control::feature::{app_key, open_fixed, seal_fixed};
use galaxy_control::link::{self, CommandLink, Identity, REQUEST, RESPONSE, Wire, command};
use galaxy_control::protocol::command::{McfPacket, decrypt, encrypt};
use prost::Message;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::{TcpListener, UdpSocket};

const PSM: u16 = 0x81;
const KEY: [u8; 32] = [0x5a; 32];

fn advert(fingerprint: &[u8], address: [u8; 6]) -> Vec<u8> {
    let table = Sha256::digest(fingerprint);
    let rotation = (SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64 / 43_200_000) as i64;
    let check = (0..10i64).fold(0u8, |a, i| a ^ table[(i - rotation).rem_euclid(32) as usize]);
    let mut raw = vec![2, 24, check, 0, 0x61, 0, 0, 0, 0, 0, 0, 0, 0, 0x21, 16, 10];
    let mut records = vec![0x51];
    records.extend(PSM.to_be_bytes());
    records.extend([10, 7, 5]);
    records.extend([0x34, 1, address[3], address[4]]);
    raw.extend(records.iter().enumerate().map(|(i, b)| b ^ table[(16 + i) % 32]));
    raw
}

fn sign_in(pc: &str, phone: &str, name: &str, fingerprint: &[u8]) -> Result<()> {
    let text = |t: &str| t.to_string();
    let device = |address: &str, name: &str, model: &str| DeviceInfo {
        bt_address: address.into(),
        device_name: name.into(),
        device_type: text("PHONE"),
        device_model: model.into(),
    };
    let blank = String::new;
    let model = if name.contains("Tab") { "SM-X528U" } else { "SM-F966U" };
    // Several can run at once, on the same account.
    let mut devices = Credentials::load()?.map(|c| c.devices).unwrap_or_default();
    devices.retain(|d| d.device_name != name && d.device_name != "Watch");
    devices.extend([device("AA:BB:CC:00:00:01", "Watch", "SM-L500"), device(phone, name, model)]);
    Credentials {
        auth_server: blank(),
        userauth_token: blank(),
        user_id: blank(),
        login_id: blank(),
        device_id: blank(),
        access_token: blank(),
        refresh_token: blank(),
        access_expires: 0,
        registration_id: blank(),
        cloud_token: blank(),
        cloud_expires: 0,
        csr: blank(),
        private_key: blank(),
        bt_address: pc.into(),
        account_key: hex::encode(KEY),
        user_fingerprint: hex::encode(fingerprint),
        revision: 1,
        device_name: text("PC"),
        devices,
    }
    .save()?;
    Ok(())
}

async fn auth(wire: &Wire, key: &[u8; 32], kind: u64, body: Value) -> Result<()> {
    let payload = encrypt(key, body.to_string().as_bytes())?;
    wire.send(McfPacket { handler: kind, payload, ..Default::default() }).await
}

async fn session(stream: bluer::l2cap::Stream, me: Identity, join: Option<String>) -> Result<()> {
    let mtu = stream.as_ref().send_mtu()?;
    let mut wire = Wire::new(stream, mtu.into());
    let session = link::accept(&mut wire, &me).await?;
    let mut link = CommandLink::new(wire, session, me);
    let request = link.next().await?;
    let body: Value = serde_json::from_slice(&request.payload[4..])?;
    println!("asked with ARRAY {} NET_ARRAY {}", body["ARRAY"], body["NET_ARRAY"]);
    let answer = |result: u8, body: Value| {
        let mut payload = vec![1, 12, result];
        payload.extend(body.to_string().into_bytes());
        command(1, RESPONSE, payload)
    };
    let ip = match join {
        None => body["ARRAY"][0]["IP"].as_str().context("no address")?.to_string(),
        Some(_) if body["NET_ARRAY"][0].is_null() => {
            link.send(6, answer(6, json!({}))).await?;
            // Closing at once could lose the answer; the PC closes instead.
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), link.next()).await;
            return Ok(());
        }
        Some(join) => {
            let mut payload = vec![1];
            payload.extend(json!({"TYPE": "swlan", "SSID": body["NET_ARRAY"][0]["SSID"]}).to_string().into_bytes());
            link.send(6, command(5, REQUEST, payload)).await?;
            let profile = link.next().await?;
            ensure!((profile.command_id, profile.msg_type) == (3, 3), "no Wi-Fi profile");
            let start = profile.payload.iter().position(|b| *b == b'{').context("no profile")?;
            let message: Value = serde_json::from_slice(&profile.payload[start..])?;
            let network: Value = serde_json::from_str(message["EXTRA"].as_str().unwrap_or(""))?;
            println!("told to join {}", network[0]["ssid"]);
            let part = |name: &str| network[0][name].as_str().unwrap_or("").trim_matches('"').to_string();
            let output = tokio::process::Command::new(join).args([part("ssid"), part("password")]).output().await?;
            let ip = String::from_utf8(output.stdout)?.trim().to_string();
            println!("joined as {ip}; {}", String::from_utf8_lossy(&output.stderr));
            let host = link.next().await?;
            println!("the PC is {}", String::from_utf8_lossy(&host.payload[1..]));
            ip
        }
    };
    let key = app_key(&session, 1);
    let listener = TcpListener::bind((ip.as_str(), 0)).await?;
    let udp = UdpSocket::bind((ip.as_str(), 0)).await?;
    link.send(6, answer(1, json!({"IP": ip, "PT": listener.local_addr()?.port()}))).await?;
    tokio::spawn(async move { while link.next().await.is_ok() {} });
    let mut wire = Wire::new(listener.accept().await?.0, 4096);
    let ours = [0x33u8; 16];
    auth(&wire, &key, 3, json!({"NE": hex::encode(ours)})).await?;
    let ack: Value = serde_json::from_slice(&decrypt(&key, &wire.receive().await?.payload)?)?;
    let iv: [u8; 16] = hex::decode(ack["NE"].as_str().unwrap_or(""))?.try_into().ok().context("no nonce")?;
    let finish = json!({"HNE": hex::encode_upper(Sha256::digest(iv)), "LUP": udp.local_addr()?.port(), "TT": 1102, "DT": 11, "ET": 1});
    auth(&wire, &key, 5, finish).await?;
    let screen = json!({"DEVICE_ID": "77", "DEVICE_TYPE": 1, "LEFT": 0, "TOP": 0, "RIGHT": 1000, "BOTTOM": 2000});
    let say = |name: &str, param: Value| {
        let text = json!({"MSG": name, "PARAM": param, "FROM": "77"}).to_string();
        McfPacket { handler: 11, payload: seal_fixed(&key, &iv, text.as_bytes()), ..Default::default() }
    };
    let mut pc = String::new();
    // Where the pointer is, to hand it back at the left edge as a phone does.
    let mut x = 0i32;
    let mut on_left = false;
    let mut buffer = [0; 2048];
    let mut moves = 0;
    loop {
        let packet = tokio::select! {
            packet = wire.receive() => packet?,
            size = udp.recv(&mut buffer) => McfPacket::decode(&buffer[..size?])?,
        };
        let data = open_fixed(&key, &iv, &packet.payload)?;
        if data[0] == b'M' {
            x += i32::from(i16::from_be_bytes([data[1], data[2]]));
            moves += 1;
            if (if on_left { x > 1000 } else { x < 0 }) && !pc.is_empty() {
                println!("pointer left after {moves} moves");
                (x, moves) = (500, 0);
                wire.send(say("FOCUS_DEVICE_CHANGED", json!({"TARGET": pc, "X": 0, "Y": 0}))).await?;
            }
            continue;
        }
        let Ok(message) = serde_json::from_slice::<Value>(&data) else {
            println!("input {}", hex::encode(&data));
            continue;
        };
        println!("message {} {}", message["MSG"], message["PARAM"]["TARGET"]);
        if message["MSG"] == "DEVICE_INFORMATION" && pc.is_empty() {
            pc = message["FROM"].as_str().unwrap_or("").to_string();
            wire.send(say("DEVICE_INFORMATION", json!({"DEVICE_LIST": [screen]}))).await?;
        }
        if message["MSG"] == "DEVICE_LAYOUT_CHANGED" {
            let own = &message["PARAM"]["DEVICE_LIST"][1];
            on_left = own["RIGHT"] == 0;
            println!("placed at {}, {}", own["LEFT"], own["TOP"]);
        }
        if message["MSG"] == "FOCUS_DEVICE_CHANGED" {
            x = message["PARAM"]["X"].as_i64().unwrap_or(0) as i32;
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    ensure!(args.len() >= 3, "usage: simulated_phone ADAPTER PC_ADDRESS NAME [JOIN_COMMAND]");
    let adapter = bluer::Session::new().await?.adapter(&args[0])?;
    let address = adapter.address().await?;
    let fingerprint: Vec<u8> = (0..32).collect();
    sign_in(&args[1], &address.to_string(), &args[2], &fingerprint)?;
    let advertisement = Advertisement {
        advertisement_type: Type::Peripheral,
        manufacturer_data: [(0x75, advert(&fingerprint, address.0))].into(),
        ..Default::default()
    };
    let _advertising = adapter.advertise(advertisement).await?;
    let listener = StreamListener::bind(SocketAddr::new(address, AddressType::LePublic, PSM)).await?;
    println!("ready on {address}");
    loop {
        let (stream, from) = listener.accept().await?;
        println!("connection from {from:?}");
        let me = Identity { account_key: KEY, address: address.0, revision: 1, peer: address_bytes(&args[1])? };
        if let Err(error) = session(stream, me, args.get(3).cloned()).await {
            println!("session ended: {error:#}");
        }
    }
}
