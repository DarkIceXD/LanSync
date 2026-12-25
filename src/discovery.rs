//! Finds the devices of a group through encrypted LAN broadcasts.
use crate::{
    control::{Control, Event},
    group::{Group, short_id},
    identity::key,
    profile::{Config, Invitation},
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
        .encrypt(&XNonce::from(nonce), payload)
        .expect("short beacon");
    [&nonce[..], &sealed].concat()
}

fn unseal<const LEN: usize>(cipher: &XChaCha20Poly1305, packet: &[u8]) -> Option<[u8; LEN]> {
    if packet.len() != 24 + LEN + 16 {
        return None;
    }
    let (nonce, sealed) = packet.split_at(24);
    let payload = cipher
        .decrypt(&XNonce::try_from(nonce).ok()?, sealed)
        .ok()?;
    payload.try_into().ok()
}

fn invitation_cipher(invitation: &Invitation) -> XChaCha20Poly1305 {
    XChaCha20Poly1305::new(&key(&invitation.secret, b"lan discovery").into())
}

fn group_cipher(group: &Group) -> XChaCha20Poly1305 {
    XChaCha20Poly1305::new(&key(&group.secret, b"group beacons").into())
}

// Devices announce their port and identity to their group, and their port to
// whoever they invited. A device without a group only listens.
fn beacons(config: &Config, port: u16) -> Vec<Vec<u8>> {
    let Some(group) = &config.group else {
        return Vec::new();
    };
    let port = port.to_be_bytes();
    let announcement = [&port[..], &config.identity()].concat();
    let invitations = config.invitations.iter().map(invitation_cipher);
    std::iter::once(seal(&group_cipher(group), &announcement))
        .chain(invitations.map(|cipher| seal(&cipher, &port)))
        .collect()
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

struct Seen {
    address: SocketAddr,
    last: Instant,
    // Until then, this device expects the other one to call.
    patience: Instant,
}

impl Seen {
    fn new(lower: bool, address: SocketAddr, now: Instant) -> Self {
        Self {
            address,
            last: now,
            patience: if lower { now } else { now + BEACON_TTL },
        }
    }
}

pub struct Discovery {
    sender: UdpSocket,
    receiver: Option<UdpSocket>,
    next_beacon: Instant,
    warned: bool,
    inviter: Option<(SocketAddr, Instant)>,
    members: BTreeMap<[u8; 32], Seen>,
    reported: Vec<[u8; 32]>,
}

impl Discovery {
    /// `optional`: other ways to connect remain, so it can do without listening.
    pub fn open(optional: bool, control: &Control) -> Result<Self> {
        let sender = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        sender.set_broadcast(true)?;
        let receiver = match listen() {
            Ok(socket) => Some(socket),
            Err(e) if optional => {
                control.emit(Event::Warning(format!("Discovery unavailable: {e:#}")));
                None
            }
            Err(e) => return Err(e),
        };
        Ok(Self {
            sender,
            receiver,
            next_beacon: Instant::now(),
            warned: false,
            inviter: None,
            members: BTreeMap::new(),
            reported: Vec::new(),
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
        self.inviter = self
            .inviter
            .filter(|(_, seen)| fresh(*seen) && config.group.is_none());
        self.members.retain(|_, seen| fresh(seen.last));
        let Some(receiver) = &self.receiver else {
            return Ok(());
        };
        let local = config.identity();
        let group = config
            .group
            .as_ref()
            .map(|group| (group, group_cipher(group)));
        let invitations: Vec<_> = config.invitations.iter().map(invitation_cipher).collect();
        let mut packet = [0; 128];
        for _ in 0..128 {
            let (size, from) = match receiver.recv_from(&mut packet) {
                Ok(received) => received,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.into()),
            };
            let packet = &packet[..size];
            let address = |high, low| SocketAddr::new(from.ip(), u16::from_be_bytes([high, low]));
            if let Some((group, cipher)) = &group {
                if let Some([high, low, peer @ ..]) = unseal::<34>(cipher, packet)
                    && peer != local
                    && !group.removed(&peer)
                {
                    let address = address(high, low);
                    let seen = self.members.entry(peer);
                    let seen = seen.or_insert_with(|| Seen::new(peer < local, address, now));
                    (seen.address, seen.last) = (address, now);
                }
            } else if let Some([high, low]) = invitations.iter().find_map(|c| unseal(c, packet)) {
                self.inviter = Some((address(high, low), now));
            }
        }
        if !self.members.keys().eq(&self.reported) {
            self.reported = self.members.keys().copied().collect();
            let ids = self.reported.iter().map(short_id).collect();
            control.emit(Event::Reachable(ids));
        }
        Ok(())
    }

    /// Leaves the calls to a device to that device for as long as it makes them.
    pub fn called_by(&mut self, device: &[u8; 32], now: Instant) {
        if let Some(seen) = self.members.get_mut(device) {
            seen.patience = now + BEACON_TTL;
        }
    }

    /// The devices to call next. All call the lowest-ranked one that answers,
    /// so every change passes through this hub.
    // Every device sees the same ordering, so two devices never wait for each
    // other to accept their call. The hub itself calls only those that do not
    // call it, because a firewall is in the way or they miss its beacons.
    pub fn elect(
        &mut self,
        local: [u8; 32],
        answers: impl Fn(&SocketAddr) -> bool,
        now: Instant,
    ) -> Vec<SocketAddr> {
        if let Some((address, _)) = self.inviter {
            return vec![address];
        }
        let mut lower = self.members.range(..local);
        let hub = lower.find(|(_, seen)| answers(&seen.address));
        let hub = hub.map(|(_, seen)| (seen.address, seen.patience));
        let Some((address, patience)) = hub else {
            let quiet = self.members.values().filter(|seen| seen.patience <= now);
            return quiet.map(|seen| seen.address).collect();
        };
        // The devices above call the hub too, and this one only once that vanished.
        for (_, seen) in self.members.range_mut(local..) {
            seen.patience = now + BEACON_TTL;
        }
        Vec::from_iter((patience <= now).then_some(address))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_call_the_lowest_ranked_one_and_it_calls_the_silent_ones() -> Result<()> {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let address = |device: u8| SocketAddr::from(([192, 168, 1, device], 1));
        let discovery = |local: u8, others: &[u8]| -> Result<Discovery> {
            let mut discovery = Discovery::open(true, &Control::new(|_| ()))?;
            for &device in others {
                let seen = Seen::new(device < local, address(device), start);
                discovery.members.insert([device; 32], seen);
            }
            Ok(discovery)
        };
        let all = |_: &SocketAddr| true;

        let mut third = discovery(3, &[1, 2, 4])?;
        assert_eq!(third.elect([3; 32], all, at(0)), [address(1)]);
        let without = |device| move |a: &SocketAddr| *a != address(device);
        assert_eq!(third.elect([3; 32], without(1), at(0)), [address(2)]);
        // The hub took over calling, for example as its firewall blocks calls.
        third.called_by(&[1; 32], at(1));
        assert!(third.elect([3; 32], all, at(7)).is_empty());
        assert_eq!(third.elect([3; 32], all, at(8)), [address(1)]);

        let mut hub = discovery(1, &[2, 3])?;
        assert!(hub.elect([1; 32], all, at(6)).is_empty());
        hub.called_by(&[2; 32], at(6));
        assert_eq!(hub.elect([1; 32], all, at(7)), [address(3)]);

        // A new hub first waits for the calls that the former one received.
        let mut second = discovery(2, &[1, 3])?;
        assert_eq!(second.elect([2; 32], all, at(60)), [address(1)]);
        second.members.remove(&[1; 32]);
        assert!(second.elect([2; 32], all, at(66)).is_empty());
        assert_eq!(second.elect([2; 32], all, at(67)), [address(3)]);
        Ok(())
    }
}
