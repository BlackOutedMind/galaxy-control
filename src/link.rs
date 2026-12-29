//! Framed packet transport and the encrypted command channel to the phone.

use std::time::Duration;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{Context, Result, anyhow, bail, ensure};
use p256::ecdh::diffie_hellman;
use p256::pkcs8::{DecodePublicKey, EncodePublicKey};
use p256::{PublicKey, SecretKey};
use prost::Message;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, split};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::{Interval, MissedTickBehavior, interval_at, timeout};
use tracing::debug;

use crate::protocol::command::{McfCommand, McfPacket, decrypt, encode_varint, encrypt, parse_frame, read_frame};

pub const REQUEST: u64 = 1;
pub const RESPONSE: u64 = 2;
/// Handler for features such as Multi Control.
pub const HANDLER_APPS: u64 = 6;
const HANDLER_AUTO_SWITCH: u64 = 1;
const HANDLER_CONTROL: u64 = 100;
/// The phone drops a quiet channel, so a harmless state query keeps it open.
const KEEPALIVE: Duration = Duration::from_secs(15);
const SEND_TIMEOUT: Duration = Duration::from_secs(5);

pub trait Transport: AsyncRead + AsyncWrite + Send + Unpin + 'static {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin + 'static> Transport for T {}

/// Who we are to the phone, and which of the account's devices we accept.
#[derive(Clone)]
pub struct Identity {
    pub account_key: [u8; 32],
    pub address: [u8; 6],
    pub revision: u32,
    pub peer: [u8; 6],
}

/// Packets over a byte stream. Reading and writing run in their own tasks, so
/// waiting for a packet can be cancelled without losing part of one.
pub struct Wire {
    pub tx: mpsc::Sender<McfPacket>,
    pub rx: mpsc::Receiver<Result<McfPacket>>,
    _tasks: JoinSet<()>,
}

impl Wire {
    /// `chunk` is the largest single write; Bluetooth channels refuse more than their MTU.
    pub fn new(stream: impl Transport, chunk: usize) -> Self {
        let (mut reader, mut writer) = split(stream);
        let (tx, mut outgoing) = mpsc::channel::<McfPacket>(256);
        let (incoming, rx) = mpsc::channel(64);
        let mut tasks = JoinSet::new();
        tasks.spawn(async move {
            loop {
                let packet = read_frame(&mut reader).await.and_then(|f| parse_frame(&f));
                let failed = packet.is_err();
                if incoming.send(packet).await.is_err() || failed {
                    return;
                }
            }
        });
        tasks.spawn(async move {
            while let Some(packet) = outgoing.recv().await {
                let mut frame = Vec::new();
                encode_varint(packet.encoded_len() as u64, &mut frame);
                frame.extend(packet.encode_to_vec());
                for part in frame.chunks(chunk.max(1)) {
                    if let Err(error) = writer.write_all(part).await {
                        debug!("write failed: {error}");
                        return;
                    }
                }
                if writer.flush().await.is_err() {
                    return;
                }
            }
        });
        Self { tx, rx, _tasks: tasks }
    }

    pub async fn send(&self, packet: McfPacket) -> Result<()> {
        send(&self.tx, packet).await
    }

    pub async fn receive(&mut self) -> Result<McfPacket> {
        self.rx.recv().await.unwrap_or_else(|| Err(anyhow!("connection closed")))
    }
}

pub async fn send(tx: &mpsc::Sender<McfPacket>, packet: McfPacket) -> Result<()> {
    tx.send_timeout(packet, SEND_TIMEOUT)
        .await
        .map_err(|_| anyhow!("the phone stopped accepting data"))
}

/// The encrypted command channel, over Bluetooth or a connection the phone
/// opened over Wi-Fi.
pub struct CommandLink {
    wire: Wire,
    key: [u8; 32],
    sequence: u64,
    context_sequence: u8,
    identity: Identity,
    keepalive: Interval,
}

impl CommandLink {
    pub fn new(wire: Wire, key: [u8; 32], identity: Identity) -> Self {
        let mut keepalive = interval_at(tokio::time::Instant::now() + KEEPALIVE, KEEPALIVE);
        keepalive.set_missed_tick_behavior(MissedTickBehavior::Delay);
        Self { wire, key, sequence: 0, context_sequence: rand::random(), identity, keepalive }
    }

    /// Announces us after the sign-in handshake.
    pub async fn hello(&mut self) -> Result<()> {
        self.send(HANDLER_CONTROL, command(3, REQUEST, vec![1])).await?;
        self.send(HANDLER_CONTROL, command(9, REQUEST, vec![])).await
    }

    pub async fn send(&mut self, handler: u64, command: McfCommand) -> Result<()> {
        self.sequence += 1;
        self.context_sequence = self.context_sequence.wrapping_add(1);
        self.wire
            .send(McfPacket {
                handler,
                sequence: self.sequence,
                payload: encrypt(&self.key, &command.encode_to_vec())?,
                adv_payload: context(self.identity.address, self.context_sequence),
                revision: self.identity.revision.into(),
                ..Default::default()
            })
            .await
    }

    /// Waits for the next feature command, answering housekeeping requests.
    pub async fn next(&mut self) -> Result<McfCommand> {
        loop {
            let packet = tokio::select! {
                packet = self.wire.receive() => packet?,
                _ = self.keepalive.tick() => {
                    self.send(HANDLER_AUTO_SWITCH, command(5, REQUEST, vec![])).await?;
                    continue;
                }
            };
            let inner = McfCommand::decode(decrypt(&self.key, &packet.payload)?.as_slice())?;
            debug!(handler = packet.handler, id = inner.command_id, kind = inner.msg_type, "command");
            match packet.handler {
                HANDLER_APPS => return Ok(inner),
                HANDLER_CONTROL if inner.msg_type == REQUEST => {
                    let body = if matches!(inner.command_id, 1 | 2) {
                        // The phone offers to move this channel to Wi-Fi. Decline: Bluetooth is enough.
                        let offer: Value = serde_json::from_slice(&inner.payload).unwrap_or_default();
                        json!({"RC": 2, "CN": offer["CN"].as_str().unwrap_or("")}).to_string().into_bytes()
                    } else {
                        vec![]
                    };
                    self.send(HANDLER_CONTROL, command(inner.command_id, RESPONSE, body)).await?;
                }
                _ => {}
            }
        }
    }
}

pub fn command(command_id: u64, msg_type: u64, payload: Vec<u8>) -> McfCommand {
    McfCommand { command_id, msg_type, payload }
}

/// The device state Samsung attaches to each command, in its unscrambled form.
fn context(address: [u8; 6], sequence: u8) -> Vec<u8> {
    let mut out = vec![2, 24, 0, 0, 0x65, 0, 0, 0, 0, 0, 0, 0, 0, 0x21, 16, 11];
    out.extend([0x51, 0, 0, 10, 7, 5, 0x44, sequence & 63]);
    out.extend(&address[3..]);
    out[15] = (out.len() - 16) as u8;
    out
}

/// Fields of the account handshake that this side reads or writes when the
/// phone is the one that connects.
#[derive(Clone, PartialEq, Message)]
struct AuthBody {
    #[prost(uint64, tag = "1")]
    command: u64,
    #[prost(int32, tag = "2")]
    result: i32,
    #[prost(bytes = "vec", tag = "3")]
    address: Vec<u8>,
    #[prost(bytes = "vec", tag = "4")]
    public_key: Vec<u8>,
    #[prost(bytes = "vec", tag = "5")]
    proof: Vec<u8>,
    #[prost(uint64, tag = "7")]
    keep: u64,
    #[prost(uint64, tag = "8")]
    revision: u64,
}

fn seal(body: &AuthBody, key: &[u8; 32]) -> Result<McfPacket> {
    // Samsung fixes this nonce to zeros.
    let nonce = [0u8; 12];
    let payload = Aes256Gcm::new(key.into())
        .encrypt(Nonce::from_slice(&nonce), body.encode_to_vec().as_slice())
        .map_err(|_| anyhow!("handshake encryption failed"))?;
    Ok(McfPacket { payload, auth_type: 1, iv: nonce.to_vec(), ..Default::default() })
}

fn open(packet: &McfPacket, key: &[u8; 32]) -> Result<AuthBody> {
    ensure!(packet.handler == 0 && packet.auth_type == 1, "not an account handshake");
    ensure!(packet.iv.is_empty() || packet.iv.len() == 12, "bad handshake nonce");
    let iv = if packet.iv.is_empty() { &[0u8; 12][..] } else { &packet.iv };
    let plain = Aes256Gcm::new(key.into())
        .decrypt(Nonce::from_slice(iv), packet.payload.as_slice())
        .map_err(|_| anyhow!("the other device is not signed in to the same account"))?;
    Ok(AuthBody::decode(plain.as_slice())?)
}

/// Answers the account handshake on a connection the phone opened, and
/// returns the session key.
pub async fn accept(wire: &mut Wire, identity: &Identity) -> Result<[u8; 32]> {
    timeout(Duration::from_secs(12), async {
        let hello = open(&wire.receive().await?, &identity.account_key)?;
        ensure!(hello.command == 1, "unexpected handshake message");
        ensure!(hello.address == identity.peer, "a device other than the chosen one tried to connect");
        let private = SecretKey::random(&mut rand::rngs::OsRng);
        let public = private.public_key().to_public_key_der()?.as_bytes().to_vec();
        let peer = PublicKey::from_public_key_der(&hello.public_key)?;
        let proof = |key: &[u8]| Sha256::digest(key)[..6].to_vec();
        let reply = AuthBody {
            command: 2,
            result: 0,
            address: identity.address.to_vec(),
            public_key: public.clone(),
            proof: proof(&hello.public_key),
            keep: 1,
            revision: identity.revision.into(),
        };
        wire.send(seal(&reply, &identity.account_key)?).await?;
        let finish = open(&wire.receive().await?, &identity.account_key)?;
        if finish.command != 3 || finish.proof != proof(&public) {
            bail!("handshake proof does not match");
        }
        let shared = diffie_hellman(private.to_nonzero_scalar(), peer.as_affine());
        Ok((*shared.raw_secret_bytes()).into())
    })
    .await
    .context("handshake timed out")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::handshake::AuthHandshake;

    fn identity(address: [u8; 6], peer: [u8; 6]) -> Identity {
        Identity { account_key: [7; 32], address, revision: 3, peer }
    }

    #[tokio::test]
    async fn both_handshake_sides_agree_on_a_key() {
        let (mut phone, pc) = tokio::io::duplex(4096);
        let mut wire = Wire::new(pc, 100);
        let me = identity([1; 6], [2; 6]);
        let theirs = AuthHandshake::new([7; 32], [2; 6], 3).unwrap();
        let (a, b) = tokio::join!(
            theirs.authenticate(&mut phone, Duration::from_secs(5)),
            accept(&mut wire, &me)
        );
        assert_eq!(a.unwrap(), b.unwrap());
    }

    #[tokio::test]
    async fn refuses_other_devices_and_accounts() {
        for (key, address) in [([7; 32], [9; 6]), ([8; 32], [2; 6])] {
            let (mut phone, pc) = tokio::io::duplex(4096);
            let mut wire = Wire::new(pc, 100);
            let theirs = AuthHandshake::new(key, address, 3).unwrap();
            phone.write_all(&theirs.initiate().unwrap()).await.unwrap();
            assert!(accept(&mut wire, &identity([1; 6], [2; 6])).await.is_err());
        }
    }
}
