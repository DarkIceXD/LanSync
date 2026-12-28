//! Finds the devices of a group through encrypted LAN broadcasts.
use crate::{
    control::{Control, Event},
    group::{Group, short_id},
    identity::key,
    profile::{Config, Invitation},
};
use anyhow::{Context, Result, anyhow};
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit},
};
use if_addrs::{IfAddr, get_if_addrs};
use socket2::{Domain, Socket, Type};
use std::{
    collections::BTreeMap,
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket},
    sync::Mutex,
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
    let invitations = config.invitations.iter().filter(|i| i.valid());
    let invitations = invitations.map(invitation_cipher);
    std::iter::once(seal(&group_cipher(group), &announcement))
        .chain(invitations.map(|cipher| seal(&cipher, &port)))
        .collect()
}

fn listen() -> Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, None)?;
    socket.set_nonblocking(true)?;
    // Multiple local profiles can listen for their own encrypted broadcasts.
    socket.set_reuse_address(true)?;
    let address = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, DISCOVERY);
    socket
        .bind(&address.into())
        .context("opening UDP discovery port")?;
    Ok(socket.into())
}

// Broadcasts go out through the network whose address they come from. Leaving
// the choice to the system could send them into a VPN only.
fn broadcast(beacons: &[Vec<u8>]) -> Result<()> {
    let networks = get_if_addrs().unwrap_or_default().into_iter();
    let shared = networks.filter(|network| !network.is_loopback() && !network.is_p2p());
    let mut from: Vec<_> = shared
        .filter_map(|network| match network.addr {
            IfAddr::V4(v4) => Some(v4.ip),
            IfAddr::V6(_) => None,
        })
        .collect();
    if from.is_empty() {
        from.push(Ipv4Addr::UNSPECIFIED);
    }
    let send = |ip| -> io::Result<()> {
        let sender = UdpSocket::bind((ip, 0))?;
        sender.set_broadcast(true)?;
        beacons.iter().try_for_each(|beacon| {
            let sent = sender.send_to(beacon, (Ipv4Addr::BROADCAST, DISCOVERY));
            sent.map(drop)
        })
    };
    let results: Vec<_> = from.into_iter().map(send).collect();
    if results.iter().any(io::Result::is_ok) {
        return Ok(());
    }
    let error = results.into_iter().find_map(io::Result::err);
    let error = error.context("no network")?;
    Err(anyhow!("announcements on the local network fail ({error})"))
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

/// Lets other devices find this one, and hears of them.
pub struct Announcer {
    port: u16,
    receiver: Option<UdpSocket>,
    due: Instant,
    failing: bool,
    reported: Vec<[u8; 32]>,
}

impl Announcer {
    /// `optional`: other ways to connect remain, so it can do without listening.
    pub fn open(port: u16, optional: bool, control: &Control) -> Result<Self> {
        let receiver = match listen() {
            Ok(socket) => Some(socket),
            Err(e) if optional => {
                control.emit(Event::Warning(Some(format!("{e:#}"))));
                None
            }
            Err(e) => return Err(e),
        };
        Ok(Self {
            port,
            receiver,
            due: Instant::now(),
            failing: false,
            reported: Vec::new(),
        })
    }

    pub fn receiver(&self) -> Option<&UdpSocket> {
        self.receiver.as_ref()
    }

    /// Announces this device if that is due. Returns when it is due again.
    pub fn announce(&mut self, config: &Config, control: &Control) -> Instant {
        let now = Instant::now();
        if now >= self.due {
            self.due = now + BEACON_INTERVAL;
            let result = broadcast(&beacons(config, self.port));
            let failing = result.is_err();
            // Without a receiver, that warning stays.
            if failing != self.failing && self.receiver.is_some() {
                control.emit(Event::Warning(result.err().map(|e| e.to_string())));
            }
            self.failing = failing;
        }
        self.due
    }

    /// Reads what others announced. Returns whether that changes whom to call.
    pub fn listen(
        &mut self,
        config: &Config,
        contacts: &Mutex<Contacts>,
        control: &Control,
    ) -> bool {
        let now = Instant::now();
        let mut contacts = contacts.lock().unwrap();
        let inviter = contacts.inviter.map(|(address, _)| address);
        contacts.forget(config, now);
        let group = config
            .group
            .as_ref()
            .map(|group| (group, group_cipher(group)));
        let invitations: Vec<_> = config.invitations.iter().map(invitation_cipher).collect();
        // Longer packets are not beacons. Windows reports them as an error.
        let mut packet = [0; 2048];
        let packets = self.receiver.iter().flat_map(|receiver| {
            std::iter::from_fn(|| match receiver.recv_from(&mut packet) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => None,
                // Others do not last, and say nothing about the next packet.
                Err(_) => Some(None),
                Ok((size, from)) => Some(Some((packet[..size].to_vec(), from))),
            })
            .take(128)
            .flatten()
            .collect::<Vec<_>>()
        });
        for (packet, from) in packets {
            let address = |high, low| SocketAddr::new(from.ip(), u16::from_be_bytes([high, low]));
            if let Some((group, cipher)) = &group {
                if let Some([high, low, peer @ ..]) = unseal::<34>(cipher, &packet)
                    && peer != contacts.local
                    && !group.removed(&peer)
                {
                    contacts.seen(peer, address(high, low), now);
                }
            } else if let Some([high, low]) = invitations.iter().find_map(|c| unseal(c, &packet)) {
                contacts.inviter = Some((address(high, low), now));
            }
        }
        let known = contacts.members.keys().eq(&self.reported);
        if !known {
            self.reported = contacts.members.keys().copied().collect();
        }
        let changed = !known || inviter != contacts.inviter.map(|(address, _)| address);
        drop(contacts);
        if !known {
            let ids = self.reported.iter().map(short_id).collect();
            control.emit(Event::Reachable(ids));
        }
        changed
    }
}

/// The devices that announced themselves lately.
pub struct Contacts {
    local: [u8; 32],
    inviter: Option<(SocketAddr, Instant)>,
    members: BTreeMap<[u8; 32], Seen>,
}

impl Contacts {
    pub fn new(local: [u8; 32]) -> Self {
        Self {
            local,
            inviter: None,
            members: BTreeMap::new(),
        }
    }

    fn seen(&mut self, peer: [u8; 32], address: SocketAddr, now: Instant) {
        let lower = peer < self.local;
        let seen = self.members.entry(peer);
        let seen = seen.or_insert_with(|| Seen::new(lower, address, now));
        (seen.address, seen.last) = (address, now);
    }

    fn forget(&mut self, config: &Config, now: Instant) {
        let fresh = |seen: Instant| now.duration_since(seen) < BEACON_TTL;
        let joining = config.group.is_none();
        self.inviter = self.inviter.filter(|(_, seen)| fresh(*seen) && joining);
        self.members.retain(|_, seen| fresh(seen.last));
    }

    /// Leaves the calls to a device to that device for as long as it makes them.
    /// It called just now, and rests at least until then.
    pub fn called_by(&mut self, device: &[u8; 32], until: Instant) {
        if let Some(seen) = self.members.get_mut(device) {
            seen.patience = until + BEACON_TTL;
        }
    }

    /// The devices to call next. All call the lowest-ranked one that answers,
    /// so every change passes through this hub.
    // Every device sees the same ordering, so two devices never wait for each
    // other to accept their call. The hub itself calls only those that do not
    // call it, because a firewall is in the way or they miss its beacons.
    pub fn elect(
        &mut self,
        answers: impl Fn(&SocketAddr) -> bool,
        now: Instant,
    ) -> Vec<SocketAddr> {
        if let Some((address, _)) = self.inviter {
            return vec![address];
        }
        let mut lower = self.members.range(..self.local);
        let hub = lower.find(|(_, seen)| answers(&seen.address));
        let hub = hub.map(|(_, seen)| (seen.address, seen.patience));
        let Some((address, patience)) = hub else {
            let quiet = self.members.values().filter(|seen| seen.patience <= now);
            return quiet.map(|seen| seen.address).collect();
        };
        // The devices above call the hub too, and this one only once that vanished.
        for (_, seen) in self.members.range_mut(self.local..) {
            seen.patience = now + BEACON_TTL;
        }
        Vec::from_iter((patience <= now).then_some(address))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_call_the_lowest_ranked_one_and_it_calls_the_silent_ones() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let address = |device: u8| SocketAddr::from(([192, 168, 1, device], 1));
        let contacts = |local: u8, others: &[u8]| {
            let mut contacts = Contacts::new([local; 32]);
            for &device in others {
                contacts.seen([device; 32], address(device), start);
            }
            contacts
        };
        let all = |_: &SocketAddr| true;

        let mut third = contacts(3, &[1, 2, 4]);
        assert_eq!(third.elect(all, at(0)), [address(1)]);
        let without = |device| move |a: &SocketAddr| *a != address(device);
        assert_eq!(third.elect(without(1), at(0)), [address(2)]);
        // The hub took over calling, for example as its firewall blocks calls.
        third.called_by(&[1; 32], at(1));
        assert!(third.elect(all, at(7)).is_empty());
        assert_eq!(third.elect(all, at(8)), [address(1)]);

        let mut hub = contacts(1, &[2, 3]);
        assert!(hub.elect(all, at(6)).is_empty());
        hub.called_by(&[2; 32], at(6));
        assert_eq!(hub.elect(all, at(7)), [address(3)]);
        // Devices whose folder takes long to look at call less often.
        hub.called_by(&[3; 32], at(30));
        assert_eq!(hub.elect(all, at(36)), [address(2)]);

        // A new hub first waits for the calls that the former one received.
        let mut second = contacts(2, &[1, 3]);
        assert_eq!(second.elect(all, at(60)), [address(1)]);
        second.members.remove(&[1; 32]);
        assert!(second.elect(all, at(66)).is_empty());
        assert_eq!(second.elect(all, at(67)), [address(3)]);
    }
}
