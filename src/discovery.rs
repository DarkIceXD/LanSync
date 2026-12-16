use anyhow::{Context, Result};
use chacha20poly1305::{aead::Aead, XChaCha20Poly1305, XNonce};
use rand::{rngs::OsRng, RngCore};
use std::{
    collections::BTreeMap,
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket},
    thread,
    time::{Duration, Instant},
};
const DISCOVERY: u16 = 43173;
const BEACON_INTERVAL: Duration = Duration::from_secs(2);
pub const BEACON_TTL: Duration = Duration::from_secs(7);

fn beacon(cipher: &XChaCha20Poly1305, payload: &[u8]) -> Vec<u8> {
    let mut nonce = [0; 24];
    OsRng.fill_bytes(&mut nonce);
    let mut packet = nonce.to_vec();
    packet.extend(
        cipher
            .encrypt(XNonce::from_slice(&nonce), payload)
            .expect("short beacon"),
    );
    packet
}
fn decode(cipher: &XChaCha20Poly1305, packet: &[u8], len: usize) -> Option<Vec<u8>> {
    if packet.len() != 24 + len + 16 {
        return None;
    }
    cipher
        .decrypt(XNonce::from_slice(&packet[..24]), &packet[24..])
        .ok()
}

pub fn advertise(ciphers: Vec<XChaCha20Poly1305>, payload: Vec<u8>) -> Result<()> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.set_broadcast(true)?;
    thread::spawn(move || {
        let mut failed = false;
        loop {
            let result = ciphers.iter().try_for_each(|cipher| {
                socket
                    .send_to(&beacon(cipher, &payload), (Ipv4Addr::BROADCAST, DISCOVERY))
                    .map(|_| ())
            });
            if let Err(e) = result {
                if !failed {
                    eprintln!("LAN advertisement failed ({e}); the guest can use --connect.");
                }
                failed = true;
            } else {
                failed = false;
            }
            thread::sleep(BEACON_INTERVAL);
        }
    });
    Ok(())
}
pub fn discovery_socket() -> Result<UdpSocket> {
    use rustix::net::{
        bind, socket_with, sockopt::set_socket_reuseaddr, AddressFamily, SocketFlags, SocketType,
    };
    let fd = socket_with(
        AddressFamily::INET,
        SocketType::DGRAM,
        SocketFlags::CLOEXEC,
        None,
    )?;
    // Multiple local profiles can listen for their own encrypted broadcasts.
    set_socket_reuseaddr(&fd, true)?;
    bind(&fd, &SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, DISCOVERY))
        .context("opening UDP discovery port")?;
    let socket = UdpSocket::from(fd);
    socket.set_nonblocking(true)?;
    Ok(socket)
}

#[derive(Default)]
pub struct Neighbors {
    creator: Option<(SocketAddr, Instant)>,
    members: BTreeMap<[u8; 32], (SocketAddr, Instant)>,
}

impl Neighbors {
    pub fn refresh(
        &mut self,
        socket: &UdpSocket,
        invitation: &XChaCha20Poly1305,
        group: Option<&XChaCha20Poly1305>,
        local_id: [u8; 32],
    ) -> Result<()> {
        let now = Instant::now();
        self.creator = self
            .creator
            .filter(|(_, seen)| now.duration_since(*seen) < BEACON_TTL);
        self.members
            .retain(|_, (_, seen)| now.duration_since(*seen) < BEACON_TTL);
        let mut packet = [0; 128];
        for _ in 0..128 {
            let (n, from) = match socket.recv_from(&mut packet) {
                Ok(data) => data,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.into()),
            };
            let bytes = &packet[..n];
            if let Some(data) = decode(invitation, bytes, 2) {
                let port = u16::from_be_bytes([data[0], data[1]]);
                if port != 0 {
                    self.creator = Some((SocketAddr::new(from.ip(), port), now));
                }
            } else if let Some(data) = group.and_then(|cipher| decode(cipher, bytes, 34)) {
                let peer: [u8; 32] = data[2..].try_into()?;
                let port = u16::from_be_bytes([data[0], data[1]]);
                if peer != local_id && port != 0 {
                    self.members
                        .insert(peer, (SocketAddr::new(from.ip(), port), now));
                }
            }
        }
        Ok(())
    }

    pub fn elected(
        &self,
        local_id: [u8; 32],
        available: impl Fn(&SocketAddr) -> bool,
    ) -> Option<SocketAddr> {
        if let Some((addr, _)) = self.creator.filter(|(addr, _)| available(addr)) {
            return Some(addr);
        }
        // Every device sees the same ordering. Only dial a lower-ranked member
        // so two peers never wait for each other to accept an outbound session.
        self.members
            .range(..local_id)
            .map(|(_, (addr, _))| *addr)
            .find(available)
    }
}
