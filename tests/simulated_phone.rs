//! Runs the whole client against a simulated phone over a fake Bluetooth
//! channel and real local TCP and UDP sockets.

use std::net::Ipv4Addr;
use std::time::Duration;

use bluer::Address;
use evdev::KeyCode;
use galaxy_control::auth::handshake::AuthHandshake;
use galaxy_control::connect::Event;
use galaxy_control::feature::{self, Feature, Offer, Options, app_key, open_fixed, seal_fixed};
use galaxy_control::input::{Held, Input, Kind};
use galaxy_control::keyboard::{self, Capture, Controls};
use galaxy_control::link::{self, CommandLink, Identity, REQUEST, RESPONSE, Wire, command};
use galaxy_control::network::Network;
use galaxy_control::placement::Placement;
use galaxy_control::protocol::command::{McfPacket, decrypt, encrypt};
use galaxy_control::remote::{Command, Ready, Remote, Status};
use prost::Message;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::DuplexStream;
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;

const PC: [u8; 6] = [1, 2, 3, 4, 5, 6];
const PHONE: [u8; 6] = [0xa1, 0xb2, 0xc3, 0xd4, 0xe5, 0xf6];
const PC_ID: &str = "564055901";

fn identity(address: [u8; 6], peer: [u8; 6]) -> Identity {
    Identity { account_key: [0x5a; 32], address, revision: 12, peer }
}

fn hotspot() -> Offer {
    Offer { ssid: "pc-galaxy".into(), password: "secret-word".into(), frequency: 2437 }
}

fn options() -> Options {
    let network = Network {
        interface: "lo".into(),
        ip: Ipv4Addr::LOCALHOST,
        mask: Ipv4Addr::new(255, 0, 0, 0),
        mac: "02:00:00:00:00:01".into(),
        wifi: false,
        ssid: String::new(),
        bssid: String::new(),
    };
    Options { identity: identity(PC, PHONE), network, feature_port: 0, command_port: 0, offer: None, reliable: false }
}

/// The phone after signing in, holding the PC's Multi Control request.
struct Phone {
    link: CommandLink,
    key: [u8; 32],
    request: Value,
}

impl Phone {
    async fn sign_in(bluetooth: DuplexStream) -> Self {
        let me = identity(PHONE, PC);
        let mut wire = Wire::new(bluetooth, 100);
        let session = link::accept(&mut wire, &me).await.unwrap();
        let mut link = CommandLink::new(wire, session, me);
        let request = link.next().await.unwrap();
        assert_eq!((request.command_id, request.msg_type), (1, REQUEST));
        assert_eq!(request.payload[..4], [1, 12, 30, 21]);
        let request: Value = serde_json::from_slice(&request.payload[4..]).unwrap();
        assert_eq!(request["ID"], "01:02:03:04:05:06");
        assert_eq!(request["ARRAY"][0]["SUBNET"], "127.0.0.0");
        Self { link, key: app_key(&session, 1), request }
    }

    async fn answer(&mut self, result: u8, body: Value) {
        let mut payload = vec![1, 12, result];
        payload.extend(body.to_string().into_bytes());
        self.link.send(6, command(1, RESPONSE, payload)).await.unwrap();
    }

    /// Accepts the PC's feature connection. `udp` off makes movement use TCP.
    async fn connect(&mut self, udp: bool) -> Data {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        self.answer(1, json!({"IP": "127.0.0.1", "PT": listener.local_addr().unwrap().port()})).await;
        let mut wire = Wire::new(listener.accept().await.unwrap().0, 7);
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let ours = [0x33u8; 16];
        send(&wire, &self.key, 3, json!({"NE": hex::encode(ours)})).await;
        let ack = receive(&mut wire, &self.key, 4).await;
        assert_eq!(ack["HNE"], hex::encode_upper(Sha256::digest(ours)));
        assert_eq!((&ack["TT"], &ack["DT"], &ack["ET"]), (&json!(1102), &json!(11), &json!(0)));
        let iv: [u8; 16] = hex::decode(ack["NE"].as_str().unwrap()).unwrap().try_into().unwrap();
        let port = if udp { socket.local_addr().unwrap().port() } else { 0 };
        let finish = json!({"HNE": hex::encode_upper(Sha256::digest(iv)), "LUP": port, "TT": 1102, "DT": 11, "ET": 1});
        send(&wire, &self.key, 5, finish).await;
        Data { wire, udp: socket, key: self.key, iv }
    }
}

async fn send(wire: &Wire, key: &[u8; 32], kind: u64, body: Value) {
    let payload = encrypt(key, body.to_string().as_bytes()).unwrap();
    wire.send(McfPacket { handler: kind, payload, ..Default::default() }).await.unwrap();
}

async fn receive(wire: &mut Wire, key: &[u8; 32], kind: u64) -> Value {
    let packet = wire.receive().await.unwrap();
    assert_eq!(packet.handler, kind);
    serde_json::from_slice(&decrypt(key, &packet.payload).unwrap()).unwrap()
}

/// The phone's end of the feature connection.
struct Data {
    wire: Wire,
    udp: UdpSocket,
    key: [u8; 32],
    iv: [u8; 16],
}

impl Data {
    async fn tcp(&mut self) -> Vec<u8> {
        let packet = timeout(Duration::from_secs(5), self.wire.receive()).await.expect("no data").unwrap();
        assert!(packet.handler == 11 && (1..=127).contains(&packet.sequence));
        open_fixed(&self.key, &self.iv, &packet.payload).unwrap()
    }

    async fn datagram(&mut self) -> Vec<u8> {
        let mut buffer = [0; 2048];
        let size = timeout(Duration::from_secs(5), self.udp.recv(&mut buffer)).await.expect("no movement").unwrap();
        let packet = McfPacket::decode(&buffer[..size]).unwrap();
        assert_eq!(packet.handler, 11);
        open_fixed(&self.key, &self.iv, &packet.payload).unwrap()
    }

    /// The next JSON message, which must be `name`.
    async fn message(&mut self, name: &str) -> Value {
        let value: Value = serde_json::from_slice(&self.tcp().await).unwrap();
        assert_eq!(value["MSG"], name);
        assert_eq!(value["FROM"], PC_ID);
        value["PARAM"].clone()
    }

    async fn say(&self, name: &str, param: Value) {
        let text = json!({"MSG": name, "PARAM": param, "FROM": "77"}).to_string();
        let payload = seal_fixed(&self.key, &self.iv, text.as_bytes());
        self.wire.send(McfPacket { handler: 11, payload, ..Default::default() }).await.unwrap();
    }

    async fn introduce(&mut self) {
        self.message("DEVICE_INFORMATION").await;
        self.message("NETWORK_INFORMATION").await;
        let screen = json!({"DEVICE_ID": "77", "DEVICE_TYPE": 1, "LEFT": 0, "TOP": 0, "RIGHT": 1000, "BOTTOM": 2000});
        self.say("DEVICE_INFORMATION", json!({"DEVICE_LIST": [screen]})).await;
        let layout = self.message("DEVICE_LAYOUT_CHANGED").await;
        assert_eq!(layout["DEVICE_LIST"][1]["LEFT"], 1920);
        self.message("DEVICE_INFORMATION").await;
        self.message("NETWORK_INFORMATION").await;
    }
}

/// The user's side: running without a Bluetooth keyboard, fed with made-up key presses.
struct User {
    keys: mpsc::Sender<Input>,
    grab: watch::Receiver<bool>,
    wanted: mpsc::UnboundedReceiver<Event>,
    status: watch::Receiver<Option<Status>>,
    commands: mpsc::UnboundedSender<Command>,
    _session: JoinHandle<anyhow::Result<()>>,
}

impl User {
    async fn start(feature: Feature) -> Self {
        let (keys, mut events) = mpsc::channel(64);
        let (tx, grab) = watch::channel(false);
        let (wants, mut wanted) = mpsc::unbounded_channel();
        let (ready, features) = mpsc::unbounded_channel();
        let address = Address::new(PHONE);
        let (shown, status) = watch::channel(None);
        let (commands, obeyed) = mpsc::unbounded_channel();
        let session = tokio::spawn(async move {
            let held = |keys: &str| Held::new(keys.parse().unwrap());
            let mut controls = Controls {
                capture: Capture::Devices(tx),
                toggle: held("leftctrl+leftalt+space"),
                next: held("leftctrl+leftalt+n"),
                sides: Vec::new(),
                placement: Placement::load(None),
                pointer_speed: 1.0,
                wheel_step: 1,
                remote: Remote { status: shown, commands: obeyed },
            };
            let names = [(address, "Phone".to_string())].into();
            let network = keyboard::Network { names, screen: (1920, 1080), wanted: wants, features };
            keyboard::run(None, &mut events, &mut controls, network).await
        });
        assert!(matches!(wanted.recv().await, Some(Event::Wanted(a, _)) if a == address));
        ready.send((address, feature)).unwrap();
        Self { keys, grab, wanted, status, commands, _session: session }
    }

    async fn input(&self, kind: Kind) {
        self.keys.send(Input { device: 1, kind }).await.unwrap();
    }

    async fn hotkey(&self, value: i32) {
        for key in [KeyCode::KEY_LEFTCTRL, KeyCode::KEY_LEFTALT, KeyCode::KEY_SPACE] {
            self.input(Kind::Key(key, value)).await;
        }
    }

    async fn grabbed(&mut self, wanted: bool) {
        timeout(Duration::from_secs(5), self.grab.wait_for(|g| *g == wanted)).await.expect("grab state").unwrap();
    }

    async fn shows(&mut self, wanted: &Status) {
        let seen = self.status.wait_for(|status| status.as_ref() == Some(wanted));
        timeout(Duration::from_secs(5), seen).await.expect("status").unwrap();
    }

    /// The connection ended: input is back and a new connection is wanted.
    async fn lost(&mut self) {
        self.grabbed(false).await;
        let mut next = async || timeout(Duration::from_secs(5), self.wanted.recv()).await.unwrap().unwrap();
        while !matches!(next().await, Event::Wanted(..)) {}
    }
}

async fn session(udp: bool) -> (Phone, Data, User) {
    let (pc, phone) = tokio::io::duplex(1 << 16);
    let opening = tokio::spawn(async move { feature::open(pc, 100, &options()).await });
    let mut phone = Phone::sign_in(phone).await;
    let mut data = phone.connect(udp).await;
    let user = User::start(opening.await.unwrap().unwrap()).await;
    data.introduce().await;
    (phone, data, user)
}

#[tokio::test]
async fn shares_keyboard_and_mouse() {
    let (_phone, mut data, mut user) = session(true).await;

    // Nothing is taken over until every key of the hotkey is up again.
    user.hotkey(1).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!*user.grab.borrow());
    user.hotkey(0).await;
    user.grabbed(true).await;
    let focus = data.message("FOCUS_DEVICE_CHANGED").await;
    assert_eq!((&focus["TARGET"], &focus["X"], &focus["Y"]), (&json!("77"), &json!(500), &json!(1000)));

    user.input(Kind::Move(5, 0)).await;
    assert_eq!(data.datagram().await[..5], [b'M', 0, 5, 0, 0]);
    user.input(Kind::Move(0, -1)).await;
    user.input(Kind::Key(KeyCode::BTN_LEFT, 1)).await;
    assert_eq!(data.datagram().await[..5], [b'M', 0, 0, 255, 255]);
    assert_eq!(data.tcp().await, [b'C', 0, 1]);
    user.input(Kind::Key(KeyCode::BTN_LEFT, 0)).await;
    assert_eq!(data.tcp().await, [b'C', 1, 1]);
    user.input(Kind::Wheel(0, -120)).await;
    assert_eq!(data.tcp().await, [b'W', 0, 0, 255, 255, 0]);
    user.input(Kind::Key(KeyCode::KEY_A, 1)).await;
    assert_eq!(data.tcp().await, [b'K', 0, 0, 0x1e]);
    user.input(Kind::Key(KeyCode::KEY_A, 0)).await;
    assert_eq!(data.tcp().await, [b'K', 1, 0, 0x1e]);

    data.say("MSG_ALIVE_CHECK", json!({})).await;
    data.message("MSG_ACK_ALIVE_CHECK").await;

    // The hotkey gives input back and lets go of the modifiers the phone saw.
    user.hotkey(1).await;
    user.grabbed(false).await;
    for expected in [[b'K', 0, 0, 0x1d], [b'K', 0, 0, 0x38], [b'K', 1, 0, 0x1d], [b'K', 1, 0, 0x38]] {
        assert_eq!(data.tcp().await, expected);
    }
    assert_eq!(data.message("FOCUS_DEVICE_CHANGED").await["TARGET"], PC_ID);
}

#[tokio::test]
async fn another_program_can_follow_and_switch() {
    let (_phone, mut data, mut user) = session(true).await;
    let ready = vec![Ready { name: "Phone".into(), network: true }];
    let on_pc = Status { keys_only: true, ready, current: None };
    let on_phone = Status { current: Some("Phone".into()), ..on_pc.clone() };
    user.shows(&on_pc).await;

    user.commands.send(Command::SwitchTo("Phone".into())).unwrap();
    user.grabbed(true).await;
    assert_eq!(data.message("FOCUS_DEVICE_CHANGED").await["TARGET"], "77");
    user.shows(&on_phone).await;
    user.input(Kind::Move(5, 0)).await;
    assert_eq!(data.datagram().await[..5], [b'M', 0, 5, 0, 0]);

    user.commands.send(Command::SwitchToPc).unwrap();
    user.grabbed(false).await;
    assert_eq!(data.message("FOCUS_DEVICE_CHANGED").await["TARGET"], PC_ID);
    user.shows(&on_pc).await;

    // A key that is down here must come up here, so switching waits for it.
    user.input(Kind::Key(KeyCode::KEY_ENTER, 1)).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    user.commands.send(Command::SwitchTo("Phone".into())).unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!*user.grab.borrow());
    user.input(Kind::Key(KeyCode::KEY_ENTER, 0)).await;
    user.grabbed(true).await;

    drop(data);
    user.shows(&Status { ready: Vec::new(), ..on_pc }).await;
}

#[tokio::test]
async fn phone_can_hand_control_back_and_end_the_session() {
    let (mut phone, mut data, mut user) = session(false).await;
    user.hotkey(1).await;
    user.hotkey(0).await;
    user.grabbed(true).await;
    assert_eq!(data.message("FOCUS_DEVICE_CHANGED").await["SEQ"], 1);

    // Without a UDP port, movement goes over TCP.
    user.input(Kind::Move(-100, -100)).await;
    assert_eq!(data.tcp().await[..5], [b'M', 255, 206, 255, 206]);
    assert_eq!(data.tcp().await[..5], [b'M', 255, 206, 255, 206]);

    user.input(Kind::Key(KeyCode::KEY_LEFTSHIFT, 1)).await;
    assert_eq!(data.tcp().await, [b'K', 0, 0, 0x2a]);
    data.say("FOCUS_DEVICE_CHANGED", json!({"TARGET": PC_ID, "X": 0, "Y": 0, "SEQ": 2})).await;
    user.grabbed(false).await;
    assert_eq!(data.tcp().await, [b'K', 1, 0, 0x2a]);
    user.input(Kind::Key(KeyCode::KEY_LEFTSHIFT, 0)).await;

    // Ending the session while the phone has control returns input too.
    user.hotkey(1).await;
    user.hotkey(0).await;
    user.grabbed(true).await;
    let again = data.message("FOCUS_DEVICE_CHANGED").await;
    assert!(again["TARGET"] != PC_ID && again["SEQ"] == 3, "a phone ignores a number that it used itself");
    phone.link.send(6, command(2, REQUEST, vec![1])).await.unwrap();
    user.lost().await;
}

#[tokio::test]
async fn losing_wifi_returns_input() {
    let (_phone, data, mut user) = session(true).await;
    user.hotkey(1).await;
    user.hotkey(0).await;
    user.grabbed(true).await;
    drop(data);
    user.lost().await;
}

#[tokio::test]
async fn phone_can_connect_back() {
    let (phone, _data, _user) = session(true).await;
    let mut stream =
        TcpStream::connect(("127.0.0.1", phone.request["ARRAY"][0]["LPT"].as_u64().unwrap() as u16)).await.unwrap();
    let key = AuthHandshake::new([0x5a; 32], PHONE, 12)
        .unwrap()
        .authenticate(&mut stream, Duration::from_secs(5))
        .await
        .unwrap();
    // Any reply proves that the channel works: this one declines a handover.
    let mut wire = Wire::new(stream, 4096);
    let offer = command(1, REQUEST, br#"{"CN":"x"}"#.to_vec()).encode_to_vec();
    wire.send(McfPacket { handler: 100, payload: encrypt(&key, &offer).unwrap(), ..Default::default() }).await.unwrap();
    let reply = decrypt(&key, &wire.receive().await.unwrap().payload).unwrap();
    assert!(String::from_utf8_lossy(&reply).contains(r#""RC":2"#));

    let stream = TcpStream::connect(("127.0.0.1", phone.request["PT"].as_u64().unwrap() as u16)).await.unwrap();
    let mut wire = Wire::new(stream, 4096);
    let theirs = hex::decode(receive(&mut wire, &phone.key, 3).await["NE"].as_str().unwrap()).unwrap();
    let ack = json!({"NE": hex::encode([9; 16]), "HNE": hex::encode(Sha256::digest(theirs)), "LUP": 0, "TT": 1100, "DT": 11, "ET": 0});
    send(&wire, &phone.key, 4, ack).await;
    let finish = receive(&mut wire, &phone.key, 5).await;
    assert_eq!(finish["HNE"], hex::encode_upper(Sha256::digest([9u8; 16])));
}

#[tokio::test]
async fn invites_the_phone_to_its_hotspot() {
    let (pc, phone) = tokio::io::duplex(1 << 16);
    let options = Options { offer: Some(hotspot()), ..options() };
    let opening = tokio::spawn(async move { feature::open(pc, 100, &options).await });
    let mut phone = Phone::sign_in(phone).await;
    let offered = &phone.request["NET_ARRAY"][0];
    assert_eq!((&offered["TYPE"], &offered["SSID"]), (&json!("swlan"), &json!("pc-galaxy")));

    let mut payload = vec![1];
    payload.extend(json!({"TYPE": "swlan", "SSID": "pc-galaxy"}).to_string().into_bytes());
    phone.link.send(6, command(5, REQUEST, payload)).await.unwrap();
    let profile = phone.link.next().await.unwrap();
    assert_eq!((profile.command_id, profile.msg_type, &profile.payload[..2]), (3, 3, &[30, 0][..]));
    let start = profile.payload.iter().position(|b| *b == b'{').unwrap();
    let message: Value = serde_json::from_slice(&profile.payload[start..]).unwrap();
    let networks: Value = serde_json::from_str(message["EXTRA"].as_str().unwrap()).unwrap();
    assert_eq!(networks[0]["ssid"], "\"pc-galaxy\"");
    assert_eq!(networks[0]["target"][0], "a1:b2:c3:d4:e5:f6");
    drop(phone);
    assert!(opening.await.unwrap().is_err());
}

#[tokio::test]
async fn explains_a_refusal() {
    let (pc, phone) = tokio::io::duplex(1 << 16);
    let opening = tokio::spawn(async move { feature::open(pc, 100, &options()).await });
    let mut phone = Phone::sign_in(phone).await;
    phone.answer(6, json!({})).await;
    let error = opening.await.unwrap().err().unwrap();
    assert!(error.to_string().contains("different networks"), "{error}");
}
