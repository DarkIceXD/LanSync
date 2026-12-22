use crate::{
    identity::{builder, key},
    model::ConnectionSide,
    profile::Config,
};
use anyhow::{ensure, Context, Result};
use lansync_contract::ProfileRole;
use serde::{de::DeserializeOwned, Serialize};
use snow::{HandshakeState, TransportState};
use std::{
    io::{self, Read, Write},
    net::TcpStream,
    time::Duration,
};

pub const CHUNK: usize = 48 * 1024;
const MAX_RECORD: usize = 65535;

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

fn send_record(socket: &mut TcpStream, body: &[u8]) -> Result<()> {
    let len = u16::try_from(body.len())?;
    socket.write_all(&len.to_be_bytes()).map_err(link_error)?;
    socket.write_all(body).map_err(link_error)?;
    Ok(())
}
fn read_record(socket: &mut TcpStream, buffer: &mut [u8]) -> Result<usize> {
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

const GROUP: &[u8] = b"lansync/group/4";

fn handshake(
    config: &Config,
    secret: &[u8],
    side: ConnectionSide,
    protocol: &[u8],
) -> Result<HandshakeState> {
    let psk = key(secret, b"handshake");
    let builder = builder()?
        .prologue(protocol)
        .local_private_key(&config.private_key)
        .psk(0, &psk);
    Ok(match side {
        ConnectionSide::Initiator => builder.build_initiator()?,
        ConnectionSide::Responder => builder.build_responder()?,
    })
}

pub enum Authenticated {
    Invitation {
        slot: usize,
        remote: [u8; 32],
        new_pin: bool,
    },
    Group([u8; 32]),
}

pub struct Channel {
    socket: TcpStream,
    noise: TransportState,
    cipher: Vec<u8>,
    clear: Vec<u8>,
}

impl Channel {
    pub fn pair(
        mut socket: TcpStream,
        config: &Config,
        side: ConnectionSide,
    ) -> Result<(Self, Authenticated)> {
        socket.set_nodelay(true)?;
        socket.set_read_timeout(Some(Duration::from_secs(8)))?;
        socket.set_write_timeout(Some(Duration::from_secs(8)))?;
        let mut cipher = [0; 256];
        let mut payload = [0; 256];
        let first = if side == ConnectionSide::Responder {
            let n = read_record(&mut socket, &mut cipher)?;
            Some(&cipher[..n])
        } else {
            None
        };
        let group = first.map_or(config.membership.is_some(), |record| record == GROUP);
        let (slot, pin, mut hs) = if group {
            let membership = config
                .membership
                .as_ref()
                .context("folder has not been enrolled")?;
            if first.is_none() {
                send_record(&mut socket, GROUP)?;
            }
            (
                None,
                None,
                handshake(config, &membership.discovery_key, side, GROUP)?,
            )
        } else if let Some(record) = first {
            ensure!(
                config.role == ProfileRole::Creator,
                "pair with the invitation creator first"
            );
            let mut matched = None;
            for (slot, pair) in config.pairings().enumerate() {
                let mut candidate = handshake(config, &pair.secret, side, b"lansync/protocol/4")?;
                if let Ok(n) = candidate.read_message(record, &mut payload) {
                    ensure!(n == 0, "unexpected handshake payload");
                    matched = Some((Some(slot), pair.peer, candidate));
                    break;
                }
            }
            matched.context("unrecognized pairing")?
        } else {
            (
                Some(0),
                config.primary.peer,
                handshake(config, &config.primary.secret, side, b"lansync/protocol/4")?,
            )
        };
        while !hs.is_handshake_finished() {
            if hs.is_my_turn() {
                let size = hs.write_message(&[], &mut cipher)?;
                send_record(&mut socket, &cipher[..size])?;
            } else {
                let size = read_record(&mut socket, &mut cipher)?;
                ensure!(
                    hs.read_message(&cipher[..size], &mut payload)? == 0,
                    "unexpected handshake payload"
                );
                if let (Some(pin), Some(remote)) = (pin, hs.get_remote_static()) {
                    ensure!(remote == pin, "peer identity differs from paired device");
                }
            }
        }
        let remote: [u8; 32] = hs
            .get_remote_static()
            .context("missing remote identity")?
            .try_into()?;
        socket.set_read_timeout(Some(Duration::from_secs(300)))?;
        socket.set_write_timeout(Some(Duration::from_secs(300)))?;
        let mut channel = Self {
            socket,
            noise: hs.into_transport_mode()?,
            clear: vec![0; MAX_RECORD],
            cipher: vec![0; MAX_RECORD],
        };
        let session = if let Some(slot) = slot {
            Authenticated::Invitation {
                slot,
                remote,
                new_pin: pin.is_none(),
            }
        } else {
            let membership = config.membership.as_ref().context("missing membership")?;
            channel.write_json(&membership.certificate)?;
            membership.verify(&remote, &channel.read_json()?)?;
            ensure!(remote != config.identity(), "connected to this device");
            Authenticated::Group(remote)
        };
        Ok((channel, session))
    }
    pub fn send(&mut self, clear: &[u8]) -> Result<()> {
        let n = self.noise.write_message(clear, &mut self.cipher)?;
        send_record(&mut self.socket, &self.cipher[..n])
    }
    pub fn recv(&mut self) -> Result<&[u8]> {
        let n = read_record(&mut self.socket, &mut self.cipher)?;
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
