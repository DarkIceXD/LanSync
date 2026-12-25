//! Accepts and places calls between devices. One thread runs one round at a time.
use crate::{
    control::{Control, Event},
    discovery::{BEACON_TTL, Discovery},
    files::Tree,
    profile::DEFAULT_PORT,
    store::Store,
    sync::sync,
    wire::Side,
};
use anyhow::{Context, Result, anyhow};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use std::{
    collections::BTreeMap,
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream},
    time::{Duration, Instant},
};

const TICK: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 100_000_000,
};

pub struct Options {
    /// The TCP port to listen on. By default 43174, or any free one.
    pub port: Option<u16>,
    /// A device to call besides the ones discovered.
    pub connect: Option<SocketAddrV4>,
    /// The pause between the rounds this device starts with another one.
    pub interval: Duration,
    /// End after one round. With `connect`, call only that address.
    pub once: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            port: None,
            connect: None,
            interval: Duration::from_secs(5),
            once: false,
        }
    }
}

fn listen(port: Option<u16>) -> io::Result<TcpListener> {
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port.unwrap_or(DEFAULT_PORT)))
        .or_else(|e| {
            // Beacons carry the actual port when local profiles share a LAN address.
            if port.is_none() && e.kind() == io::ErrorKind::AddrInUse {
                TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0))
            } else {
                Err(e)
            }
        })?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

// Raw socket errors do not say what to do about them.
fn connect(address: &SocketAddr) -> Result<TcpStream> {
    use io::ErrorKind::*;
    TcpStream::connect_timeout(address, Duration::from_secs(3)).map_err(|e| match e.kind() {
        ConnectionRefused => {
            anyhow!("the other device does not accept connections; start sync there")
        }
        TimedOut | HostUnreachable | NetworkUnreachable => {
            anyhow!("the other device cannot be reached; check the network and firewall on both")
        }
        _ => e.into(),
    })
}

/// Syncs with the other devices until `control` stops it, or for one round
/// with `once`. Returns the unresolved conflicts of that round.
pub fn run(store: &Store, options: Options, control: &Control) -> Result<usize> {
    // Rounds change the config, for example once another device removed this one.
    let current = || {
        let config = store.config()?;
        config.ensure_member()?;
        anyhow::Ok(config)
    };
    let mut config = current()?;
    let tree = Tree::open(&config.root, config.folder_id, control)?;
    let round = |socket, side| {
        let (device, conflicts) = sync(socket, side, store, &tree, control)?;
        control.emit(Event::RoundCompleted { conflicts });
        anyhow::Ok((device, conflicts))
    };
    let call = |address: SocketAddr| round(connect(&address)?, Side::Initiator);
    if let Some(address) = options.connect.filter(|_| options.once) {
        return Ok(call(address.into())?.1);
    }

    let listener = listen(options.port).context("opening the sync port")?;
    let port = listener.local_addr()?.port();
    control.emit(Event::Listening { port });
    let id = config.identity();
    let preferred = options.connect.or(config.address).map(SocketAddr::V4);
    let reachable = preferred.is_some() || config.group.is_some();
    let mut discovery = Discovery::open(reachable, control)?;
    let started = Instant::now();
    // When to call an address again, and whether it answered the last time.
    let mut calls: BTreeMap<SocketAddr, (Instant, bool)> = BTreeMap::new();
    let mut last_error = None;
    while !control.stopped() {
        discovery.poll(&config, port, control)?;
        match listener.accept() {
            Ok((socket, _)) => {
                match round(socket, Side::Responder) {
                    Ok((_, conflicts)) if options.once => return Ok(conflicts),
                    Ok((device, _)) => discovery.called_by(&device, Instant::now()),
                    Err(e) => control.emit(Event::SessionEnded {
                        reason: format!("{e:#}"),
                    }),
                }
                config = current()?;
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
            Err(e) => return Err(e.into()),
        }
        let now = Instant::now();
        calls.retain(|_, (again, _)| *again > now);
        let answers =
            |address: &SocketAddr| calls.get(address).is_none_or(|(_, answered)| *answered);
        let next = preferred
            .into_iter()
            .chain(discovery.elect(id, answers, now))
            .find(|address| !calls.contains_key(address));
        if let Some(address) = next {
            let (pause, answered) = match call(address) {
                Ok((_, conflicts)) if options.once => return Ok(conflicts),
                Ok(_) => (options.interval, true),
                Err(e) => {
                    control.emit(Event::RetryScheduled {
                        address: address.to_string(),
                        reason: format!("{e:#}"),
                    });
                    last_error = Some(e);
                    (BEACON_TTL, false)
                }
            };
            calls.insert(address, (Instant::now() + pause, answered));
            config = current()?;
        }
        if options.once && started.elapsed() >= Duration::from_secs(10) {
            return Err(last_error.unwrap_or_else(|| {
                anyhow!("no paired device discovered; check Wi-Fi or use --connect")
            }));
        }
        // Wake for a call, a beacon that is due or a stop.
        let _ = poll(&mut [PollFd::new(&listener, PollFlags::IN)], Some(&TICK));
    }
    Ok(0)
}
