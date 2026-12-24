//! The authenticated, encrypted channel between two devices.
use crate::{
    control::Control,
    identity::{builder, key},
    profile::{Config, Role},
};
use anyhow::{Context, Result, ensure};
use serde::{Serialize, de::DeserializeOwned};
use snow::{HandshakeState, TransportState};
use std::{
    io::{self, Read, Write},
    net::TcpStream,
    sync::Arc,
    time::Duration,
};

pub const CHUNK: usize = 48 * 1024;
const MAX_RECORD: usize = 65535;

// Members announce themselves with this record. Any other first record is the
// start of an invitation handshake.
const GROUP: &[u8] = b"lansync/group/4";
const INVITATION: &[u8] = b"lansync/invitation/5";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Initiator,
    Responder,
}

pub enum Peer {
    /// The other end of the invitation in this slot.
    Invited { slot: usize, device: [u8; 32] },
    /// A device with a certificate of the group.
    Member([u8; 32]),
}

// Raw socket errors do not say that the reason is on the other device.
fn link_error(e: io::Error) -> anyhow::Error {
    use io::ErrorKind::*;
    let message = match e.kind() {
        UnexpectedEof | BrokenPipe | ConnectionReset | ConnectionAborted => {
            "the other device ended the session; check its activity if this repeats"
        }
        WouldBlock | TimedOut => "the other device stopped responding",
        _ => return e.into(),
    };
    anyhow::anyhow!(message)
}

fn send_record(mut socket: &TcpStream, body: &[u8]) -> Result<()> {
    let len = u16::try_from(body.len())?;
    socket.write_all(&len.to_be_bytes()).map_err(link_error)?;
    socket.write_all(body).map_err(link_error)
}

fn read_record(mut socket: &TcpStream, buffer: &mut [u8]) -> Result<usize> {
    let mut size = [0; 2];
    socket.read_exact(&mut size).map_err(link_error)?;
    let size = u16::from_be_bytes(size) as usize;
    ensure!(
        size > 0 && size <= buffer.len(),
        "invalid encrypted record length"
    );
    socket.read_exact(&mut buffer[..size]).map_err(link_error)?;
    Ok(size)
}

fn set_timeout(socket: &TcpStream, seconds: u64) -> io::Result<()> {
    let timeout = Some(Duration::from_secs(seconds));
    socket.set_read_timeout(timeout)?;
    socket.set_write_timeout(timeout)
}

fn handshake(
    config: &Config,
    secret: &[u8],
    side: Side,
    protocol: &[u8],
) -> Result<HandshakeState> {
    let psk = key(secret, b"handshake");
    let builder = builder()?
        .prologue(protocol)
        .local_private_key(&config.private_key)
        .psk(0, &psk);
    Ok(match side {
        Side::Initiator => builder.build_initiator()?,
        Side::Responder => builder.build_responder()?,
    })
}

// Finds the invitation whose secret opens the caller's first record.
fn match_invitation(config: &Config, record: &[u8]) -> Result<(usize, HandshakeState)> {
    ensure!(
        config.role == Role::Creator,
        "pair with the invitation creator first"
    );
    let mut payload = [0; 256];
    for (slot, pair) in config.pairings().enumerate() {
        let mut candidate = handshake(config, &pair.secret, Side::Responder, INVITATION)?;
        if let Ok(size) = candidate.read_message(record, &mut payload) {
            ensure!(size == 0, "unexpected handshake payload");
            return Ok((slot, candidate));
        }
    }
    anyhow::bail!("unknown invitation; both devices need the current LANSync version")
}

pub struct Channel {
    socket: Arc<TcpStream>,
    noise: TransportState,
    cipher: Vec<u8>,
    clear: Vec<u8>,
}

impl Channel {
    pub fn open(
        socket: TcpStream,
        side: Side,
        config: &Config,
        control: &Control,
    ) -> Result<(Self, Peer)> {
        let socket = Arc::new(socket);
        control.attach(&socket)?;
        socket.set_nodelay(true)?;
        set_timeout(&socket, 8)?;
        let mut cipher = [0; 256];
        let member = |side| {
            let membership = config
                .membership
                .as_ref()
                .context("pair this device first")?;
            handshake(config, &membership.discovery_key, side, GROUP)
        };
        let (slot, mut hs) = match side {
            Side::Initiator if config.membership.is_some() => {
                send_record(&socket, GROUP)?;
                (None, member(side)?)
            }
            Side::Initiator => {
                let invitation = config.pairings().next().context("missing invitation")?;
                let hs = handshake(config, &invitation.secret, side, INVITATION)?;
                (Some(0), hs)
            }
            Side::Responder => {
                let size = read_record(&socket, &mut cipher)?;
                if &cipher[..size] == GROUP {
                    (None, member(side)?)
                } else {
                    let (slot, hs) = match_invitation(config, &cipher[..size])?;
                    (Some(slot), hs)
                }
            }
        };
        // Once a device used an invitation, it belongs to that identity only.
        let pin = slot.and_then(|slot| config.pairings().nth(slot)?.peer);
        let mut payload = [0; 256];
        while !hs.is_handshake_finished() {
            if hs.is_my_turn() {
                let size = hs.write_message(&[], &mut cipher)?;
                send_record(&socket, &cipher[..size])?;
            } else {
                let size = read_record(&socket, &mut cipher)?;
                ensure!(
                    hs.read_message(&cipher[..size], &mut payload)? == 0,
                    "unexpected handshake payload"
                );
                if let (Some(pin), Some(remote)) = (pin, hs.get_remote_static()) {
                    ensure!(remote == pin, "peer identity differs from paired device");
                }
            }
        }
        let device: [u8; 32] = hs
            .get_remote_static()
            .context("missing remote identity")?
            .try_into()?;
        ensure!(device != config.identity(), "connected to this device");
        set_timeout(&socket, 300)?;
        let mut channel = Self {
            socket,
            noise: hs.into_transport_mode()?,
            clear: vec![0; MAX_RECORD],
            cipher: vec![0; MAX_RECORD],
        };
        if let Some(slot) = slot {
            return Ok((channel, Peer::Invited { slot, device }));
        }
        let membership = config.membership.as_ref().context("missing membership")?;
        channel.write_json(&membership.certificate)?;
        membership.verify(&device, &channel.read_json()?)?;
        Ok((channel, Peer::Member(device)))
    }

    pub fn send(&mut self, clear: &[u8]) -> Result<()> {
        let n = self.noise.write_message(clear, &mut self.cipher)?;
        send_record(&self.socket, &self.cipher[..n])
    }

    pub fn recv(&mut self) -> Result<&[u8]> {
        let n = read_record(&self.socket, &mut self.cipher)?;
        let n = self
            .noise
            .read_message(&self.cipher[..n], &mut self.clear)?;
        Ok(&self.clear[..n])
    }

    pub fn write_json(&mut self, value: &impl Serialize) -> Result<()> {
        self.send(&serde_json::to_vec(value)?)
    }

    pub fn read_json<T: DeserializeOwned>(&mut self) -> Result<T> {
        Ok(serde_json::from_slice(self.recv()?)?)
    }
}
