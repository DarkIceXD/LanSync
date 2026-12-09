use crate::{
    files::Tree,
    state::{Config, Side, Store},
    sync,
    wire::{key, Channel},
};
use anyhow::{ensure, Context, Result};
use chacha20poly1305::{
    aead::{Aead, KeyInit},
    XChaCha20Poly1305, XNonce,
};
use rand::{rngs::OsRng, RngCore};
use std::{
    collections::BTreeMap,
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket},
    thread,
    time::{Duration, Instant},
};

const DISCOVERY: u16 = 43173;
const BEACON_INTERVAL: Duration = Duration::from_secs(2);
const BEACON_TTL: Duration = Duration::from_secs(7);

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

fn advertise(ciphers: Vec<XChaCha20Poly1305>, payload: Vec<u8>) -> Result<()> {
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
fn discovery_socket() -> Result<UdpSocket> {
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
struct Neighbors {
    creator: Option<(SocketAddr, Instant)>,
    members: BTreeMap<[u8; 32], (SocketAddr, Instant)>,
}

impl Neighbors {
    fn refresh(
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

    fn elected(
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

fn round(
    socket: TcpStream,
    store: &Store,
    tree: &Tree,
    config: &mut Config,
    side: Side,
) -> Result<usize> {
    // Keep an incomplete pin or membership write out of subsequent sessions.
    let mut active = store.load("config.json")?;
    let result = Channel::pair(socket, store, &mut active, side)
        .context("authenticating the encrypted session")
        .and_then(|(mut channel, session)| {
            sync::sync(&mut channel, &mut active, store, tree, side, &session)
        });
    *config = if result.is_ok() {
        active
    } else {
        store.load("config.json")?
    };
    result
}

fn listen(port: Option<u16>) -> Result<TcpListener> {
    let listener =
        TcpListener::bind((Ipv4Addr::UNSPECIFIED, port.unwrap_or(43174))).or_else(|e| {
            // Discovery advertises the actual port when local profiles share a LAN address.
            if port.is_none() && e.kind() == io::ErrorKind::AddrInUse {
                TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0))
            } else {
                Err(e)
            }
        })?;
    eprintln!("Listening on TCP port {}.", listener.local_addr()?.port());
    Ok(listener)
}

pub fn run(
    store: &Store,
    mut config: Config,
    port: Option<u16>,
    connect: Option<SocketAddrV4>,
    interval: Duration,
    once: bool,
    report: bool,
) -> Result<usize> {
    let tree = Tree::open(&config.root, config.folder_id)?;
    let creator = config.side == Side::Host;
    let id = config.identity();
    let invitation_cipher = |pair: &crate::state::Pairing| {
        XChaCha20Poly1305::new(&key(&pair.secret, b"lan discovery").into())
    };
    let completed = |count| {
        if report {
            eprintln!("Sync complete. Conflicts {count}");
        }
        count
    };
    if creator {
        ensure!(connect.is_none(), "use --connect on a joining device");
        if config.membership.is_none() {
            store
                .group_history()
                .checkpoint(&crate::state::Manifest::new())?;
            config.membership = Some(config.enroll(&id)?);
            config.group_generation = tree.generation;
            store.save("config.json", &config)?;
        }
        let listener = listen(port)?;
        let port = listener.local_addr()?.port();
        if let Err(e) = advertise(
            config.pairings().map(invitation_cipher).collect(),
            port.to_be_bytes().to_vec(),
        ) {
            eprintln!("Discovery unavailable ({e:#}); peers can use --connect.");
        }
        for socket in listener.incoming() {
            match round(socket?, store, &tree, &mut config, Side::Host) {
                Ok(count) => {
                    completed(count);
                    if once {
                        return Ok(count);
                    }
                }
                Err(e) => eprintln!("Session ended: {e:#}"),
            }
        }
        return Ok(0);
    }

    let dial = |addr, config: &mut Config| {
        let socket = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
        round(socket, store, &tree, config, Side::Guest)
    };
    let direct = connect.map(SocketAddr::V4);
    if let Some(addr) = direct.filter(|_| once) {
        return dial(addr, &mut config).map(completed);
    }
    let listener = listen(port)?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let discovery = match discovery_socket() {
        Ok(socket) => Some(socket),
        Err(e) if direct.is_some() => {
            eprintln!("Discovery unavailable: {e:#}");
            None
        }
        Err(e) => return Err(e),
    };
    let invitation = invitation_cipher(&config.primary);
    let mut group = None;
    let mut neighbors = Neighbors::default();
    let start = Instant::now();
    let mut retry_after = BTreeMap::new();
    let mut last_error = None;
    let mut next_round = start;
    loop {
        if group.is_none() {
            if let Some(member) = &config.membership {
                let cipher =
                    XChaCha20Poly1305::new(&key(&member.discovery_key, b"group beacons").into());
                let mut payload = port.to_be_bytes().to_vec();
                payload.extend(id);
                if let Err(e) = advertise(vec![cipher.clone()], payload) {
                    eprintln!("Discovery advertisement unavailable: {e:#}");
                }
                group = Some(cipher);
            }
        }
        if let Some(socket) = &discovery {
            neighbors.refresh(socket, &invitation, group.as_ref(), id)?;
        }
        match listener.accept() {
            Ok((socket, _)) => match round(socket, store, &tree, &mut config, Side::Host) {
                Ok(count) => {
                    completed(count);
                    if once {
                        return Ok(count);
                    }
                }
                Err(e) => eprintln!("Session ended: {e:#}"),
            },
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
            Err(e) => return Err(e.into()),
        }
        let now = Instant::now();
        if now >= next_round {
            retry_after.retain(|_, expiry| *expiry > now);
            let available = |addr: &SocketAddr| !retry_after.contains_key(addr);
            let target = direct
                .filter(available)
                .or_else(|| neighbors.elected(id, available));
            if let Some(address) = target {
                match dial(address, &mut config) {
                    Ok(count) => {
                        completed(count);
                        if once {
                            return Ok(count);
                        }
                        next_round = Instant::now() + interval;
                    }
                    Err(e) => {
                        eprintln!("Will retry {address}: {e:#}");
                        last_error = Some(e);
                        retry_after.insert(address, Instant::now() + BEACON_TTL);
                    }
                }
            }
        }
        if once && start.elapsed() >= Duration::from_secs(10) {
            return Err(last_error.unwrap_or_else(|| {
                anyhow::anyhow!("no paired device discovered; check Wi-Fi or use --connect IP:PORT")
            }));
        }
        thread::sleep(Duration::from_millis(100));
    }
}
