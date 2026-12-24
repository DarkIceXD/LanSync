//! Accepts and places calls between devices. One thread runs one round at a time.
use crate::{
    control::{Control, Event},
    discovery::{BEACON_TTL, Discovery},
    files::Tree,
    model::Manifest,
    profile::{DEFAULT_PORT, Role},
    store::Store,
    sync::sync,
    wire::Side,
};
use anyhow::{Context, Result, anyhow, ensure};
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
    /// A device to try before the ones discovered.
    pub connect: Option<SocketAddrV4>,
    /// The pause between the rounds a joined device starts.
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

/// Syncs with the other devices until `control` stops it, or for one round
/// with `once`. Returns the unresolved conflicts of that round.
pub fn run(store: &Store, options: Options, control: &Control) -> Result<usize> {
    let mut config = store.config()?;
    ensure!(
        config.role == Role::Joined || options.connect.is_none(),
        "use --connect on a joined device"
    );
    let tree = Tree::open(&config.root, config.folder_id, control)?;
    if config.role == Role::Creator && config.membership.is_none() {
        store.checkpoint(&Manifest::new())?;
        config.membership = Some(config.enroll(&config.identity())?);
        config.generation = tree.generation;
        store.save_config(&config)?;
    }
    let round = |socket, side| {
        let conflicts = sync(socket, side, store, &tree, control)?;
        control.emit(Event::RoundCompleted { conflicts });
        anyhow::Ok(conflicts)
    };
    let call = |address: SocketAddr| {
        let socket = TcpStream::connect_timeout(&address, Duration::from_secs(3))?;
        round(socket, Side::Initiator)
    };
    if let Some(address) = options.connect.filter(|_| options.once) {
        return call(address.into());
    }

    let listener = listen(options.port).context("opening the sync port")?;
    let port = listener.local_addr()?.port();
    control.emit(Event::Listening { port });
    let id = config.identity();
    let preferred = options.connect.or(config.address).map(SocketAddr::V4);
    let mut discovery = Discovery::open(config.role, preferred.is_some(), control)?;
    let started = Instant::now();
    let mut next_call = started;
    let mut retry_after = BTreeMap::new();
    let mut last_error = None;
    while !control.stopped() {
        discovery.poll(&config, port, control)?;
        match listener.accept() {
            Ok((socket, _)) => {
                match round(socket, Side::Responder) {
                    Ok(conflicts) if options.once => return Ok(conflicts),
                    Ok(_) => (),
                    Err(e) => control.emit(Event::SessionEnded {
                        reason: format!("{e:#}"),
                    }),
                }
                config = store.config()?;
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
            Err(e) => return Err(e.into()),
        }
        // The creator only answers calls.
        if config.role == Role::Joined {
            let now = Instant::now();
            retry_after.retain(|_, expiry| *expiry > now);
            let available = |address: &SocketAddr| !retry_after.contains_key(address);
            if now >= next_call
                && let Some(address) = preferred
                    .filter(available)
                    .or_else(|| discovery.elect(id, available))
            {
                match call(address) {
                    Ok(conflicts) if options.once => return Ok(conflicts),
                    Ok(_) => next_call = Instant::now() + options.interval,
                    Err(e) => {
                        control.emit(Event::RetryScheduled {
                            address: address.to_string(),
                            reason: format!("{e:#}"),
                        });
                        last_error = Some(e);
                        retry_after.insert(address, Instant::now() + BEACON_TTL);
                    }
                }
                config = store.config()?;
            }
            if options.once && started.elapsed() >= Duration::from_secs(10) {
                return Err(last_error.unwrap_or_else(|| {
                    anyhow!("no paired device discovered; check Wi-Fi or use --connect")
                }));
            }
        }
        // Wake for a call, a beacon that is due or a stop.
        let _ = poll(&mut [PollFd::new(&listener, PollFlags::IN)], Some(&TICK));
    }
    Ok(0)
}
