use crate::{
    discovery::{advertise, discovery_socket, Neighbors, BEACON_TTL},
    files::Tree,
    identity::key,
    model::{ConnectionSide, Manifest},
    profile::{Config, Pairing},
    report::Reporter,
    store::Store,
    sync,
    wire::Channel,
};
use anyhow::{ensure, Context, Result};
use chacha20poly1305::{aead::KeyInit, XChaCha20Poly1305};
use lansync_contract::{Event, ProfileRole};
use std::{
    collections::BTreeMap,
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream},
    thread,
    time::{Duration, Instant},
};

fn round(
    socket: TcpStream,
    store: &Store,
    tree: &Tree,
    config: &mut Config,
    side: ConnectionSide,
    reporter: Reporter,
) -> Result<usize> {
    // Keep an incomplete pin or membership write out of subsequent sessions.
    let mut active = store.config()?;
    let result = Channel::pair(socket, &active, side)
        .context("authenticating the encrypted session")
        .and_then(|(mut channel, session)| {
            sync::sync(
                &mut channel,
                &mut active,
                store,
                tree,
                side,
                session,
                reporter,
            )
        });
    *config = if result.is_ok() {
        active
    } else {
        store.config()?
    };
    result
}

fn listen(port: Option<u16>, reporter: Reporter) -> Result<TcpListener> {
    let listener =
        TcpListener::bind((Ipv4Addr::UNSPECIFIED, port.unwrap_or(43174))).or_else(|e| {
            // Discovery advertises the actual port when local profiles share a LAN address.
            if port.is_none() && e.kind() == io::ErrorKind::AddrInUse {
                TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0))
            } else {
                Err(e)
            }
        })?;
    reporter.emit(Event::Listening {
        port: listener.local_addr()?.port(),
    });
    Ok(listener)
}

pub fn run(
    store: &Store,
    mut config: Config,
    port: Option<u16>,
    connect: Option<SocketAddrV4>,
    interval: Duration,
    once: bool,
    reporter: Reporter,
) -> Result<usize> {
    let tree = Tree::open(&config.root, config.folder_id)?;
    let creator = config.role == ProfileRole::Creator;
    let id = config.identity();
    let invitation_cipher =
        |pair: &Pairing| XChaCha20Poly1305::new(&key(&pair.secret, b"lan discovery").into());
    let completed = |conflicts| {
        reporter.emit(Event::RoundCompleted { conflicts });
        conflicts
    };
    if creator {
        ensure!(connect.is_none(), "use --connect on a joining device");
        if config.membership.is_none() {
            store.group_history().checkpoint(&Manifest::new())?;
            config.membership = Some(config.enroll(&id)?);
            config.group_generation = tree.generation;
            store.save_config(&config)?;
        }
        let listener = listen(port, reporter)?;
        let port = listener.local_addr()?.port();
        if let Err(e) = advertise(
            config.pairings().map(invitation_cipher).collect(),
            port.to_be_bytes().to_vec(),
        ) {
            eprintln!("Discovery unavailable ({e:#}); peers can use --connect.");
        }
        for socket in listener.incoming() {
            match round(
                socket?,
                store,
                &tree,
                &mut config,
                ConnectionSide::Responder,
                reporter,
            ) {
                Ok(count) => {
                    completed(count);
                    if once {
                        return Ok(count);
                    }
                }
                Err(e) => reporter.emit(Event::SessionEnded {
                    reason: format!("{e:#}"),
                }),
            }
        }
        return Ok(0);
    }

    let dial = |addr, config: &mut Config| {
        let socket = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
        round(
            socket,
            store,
            &tree,
            config,
            ConnectionSide::Initiator,
            reporter,
        )
    };
    let direct = connect.map(SocketAddr::V4);
    if let Some(addr) = direct.filter(|_| once) {
        return dial(addr, &mut config).map(completed);
    }
    let listener = listen(port, reporter)?;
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
            Ok((socket, _)) => match round(
                socket,
                store,
                &tree,
                &mut config,
                ConnectionSide::Responder,
                reporter,
            ) {
                Ok(count) => {
                    completed(count);
                    if once {
                        return Ok(count);
                    }
                }
                Err(e) => reporter.emit(Event::SessionEnded {
                    reason: format!("{e:#}"),
                }),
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
                        reporter.emit(Event::RetryScheduled {
                            address: address.to_string(),
                            reason: format!("{e:#}"),
                        });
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
