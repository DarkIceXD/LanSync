//! Finds the devices of a group through encrypted LAN broadcasts.
use crate::{
    control::{Control, Event},
    identity::key,
    profile::{Config, Role},
};
use anyhow::{Context, Result};
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit},
};
use rustix::net::{
    AddressFamily, SocketFlags, SocketType, bind, socket_with, sockopt::set_socket_reuseaddr,
};
use std::{
    collections::BTreeMap,
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket},
    time::{Duration, Instant},
};

const DISCOVERY: u16 = 43173;
const BEACON_INTERVAL: Duration = Duration::from_secs(2);
pub const BEACON_TTL: Duration = Duration::from_secs(7);

fn seal(cipher: &XChaCha20Poly1305, payload: &[u8]) -> Vec<u8> {
    let nonce: [u8; 24] = rand::random();
    let sealed = cipher
        .encrypt(XNonce::from_slice(&nonce), payload)
        .expect("short beacon");
    [&nonce[..], &sealed].concat()
}

fn unseal<const LEN: usize>(cipher: &XChaCha20Poly1305, packet: &[u8]) -> Option<[u8; LEN]> {
    if packet.len() != 24 + LEN + 16 {
        return None;
    }
    let (nonce, sealed) = packet.split_at(24);
    let payload = cipher.decrypt(XNonce::from_slice(nonce), sealed).ok()?;
    payload.try_into().ok()
}

// The creator announces its port under every invitation. Joined devices announce
// their port and identity to the group.
fn invitation_ciphers(config: &Config) -> impl Iterator<Item = XChaCha20Poly1305> {
    config
        .pairings()
        .map(|pair| XChaCha20Poly1305::new(&key(&pair.secret, b"lan discovery").into()))
}

fn group_cipher(config: &Config) -> Option<XChaCha20Poly1305> {
    let membership = config.membership.as_ref()?;
    Some(XChaCha20Poly1305::new(
        &key(&membership.discovery_key, b"group beacons").into(),
    ))
}

fn beacons(config: &Config, port: u16) -> Vec<Vec<u8>> {
    let port = port.to_be_bytes();
    match config.role {
        Role::Creator => invitation_ciphers(config)
            .map(|cipher| seal(&cipher, &port))
            .collect(),
        Role::Joined => group_cipher(config)
            .map(|cipher| seal(&cipher, &[&port[..], &config.identity()].concat()))
            .into_iter()
            .collect(),
    }
}

fn listen() -> Result<UdpSocket> {
    let fd = socket_with(
        AddressFamily::INET,
        SocketType::DGRAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )?;
    // Multiple local profiles can listen for their own encrypted broadcasts.
    set_socket_reuseaddr(&fd, true)?;
    bind(&fd, &SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, DISCOVERY))
        .context("opening UDP discovery port")?;
    Ok(fd.into())
}

pub struct Discovery {
    sender: UdpSocket,
    // The creator waits for other devices to call, so it does not listen.
    receiver: Option<UdpSocket>,
    next_beacon: Instant,
    warned: bool,
    creator: Option<(SocketAddr, Instant)>,
    members: BTreeMap<[u8; 32], (SocketAddr, Instant)>,
}

impl Discovery {
    /// `optional`: the caller also knows an address, so it can do without listening.
    pub fn open(role: Role, optional: bool, control: &Control) -> Result<Self> {
        let sender = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        sender.set_broadcast(true)?;
        let receiver = match role {
            Role::Creator => None,
            Role::Joined => match listen() {
                Ok(socket) => Some(socket),
                Err(e) if optional => {
                    control.emit(Event::Warning(format!("Discovery unavailable: {e:#}")));
                    None
                }
                Err(e) => return Err(e),
            },
        };
        Ok(Self {
            sender,
            receiver,
            next_beacon: Instant::now(),
            warned: false,
            creator: None,
            members: BTreeMap::new(),
        })
    }

    /// Announces this device when that is due and reads what others announced.
    pub fn poll(&mut self, config: &Config, port: u16, control: &Control) -> Result<()> {
        let now = Instant::now();
        if now >= self.next_beacon {
            self.next_beacon = now + BEACON_INTERVAL;
            let sent = beacons(config, port).iter().try_for_each(|beacon| {
                self.sender
                    .send_to(beacon, (Ipv4Addr::BROADCAST, DISCOVERY))
                    .map(drop)
            });
            if let Err(e) = &sent
                && !self.warned
            {
                control.emit(Event::Warning(format!(
                    "LAN announcements fail ({e}); other devices can connect by address."
                )));
            }
            self.warned = sent.is_err();
        }
        let fresh = |seen: Instant| now.duration_since(seen) < BEACON_TTL;
        self.creator = self.creator.filter(|(_, seen)| fresh(*seen));
        self.members.retain(|_, (_, seen)| fresh(*seen));
        let Some(receiver) = &self.receiver else {
            return Ok(());
        };
        let invitations: Vec<_> = invitation_ciphers(config).collect();
        let group = group_cipher(config);
        let mut packet = [0; 128];
        for _ in 0..128 {
            let (size, from) = match receiver.recv_from(&mut packet) {
                Ok(received) => received,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.into()),
            };
            let packet = &packet[..size];
            let address = |high, low| SocketAddr::new(from.ip(), u16::from_be_bytes([high, low]));
            if let Some([high, low]) = invitations.iter().find_map(|c| unseal(c, packet)) {
                self.creator = Some((address(high, low), now));
            } else if let Some([high, low, peer @ ..]) =
                group.as_ref().and_then(|c| unseal::<34>(c, packet))
            {
                self.members.insert(peer, (address(high, low), now));
            }
        }
        Ok(())
    }

    /// The device to call next: the creator, or else the lowest-ranked member.
    // Every device sees the same ordering. Only call a lower-ranked member, so
    // two devices never wait for each other to accept their call.
    pub fn elect(
        &self,
        local: [u8; 32],
        available: impl Fn(&SocketAddr) -> bool,
    ) -> Option<SocketAddr> {
        self.creator
            .iter()
            .chain(self.members.range(..local).map(|(_, seen)| seen))
            .map(|(address, _)| *address)
            .find(available)
    }
}
