//! Accepts and places calls between devices. One round runs at a time. A thread
//! beside it answers callers meanwhile and lets other devices find this one.
use crate::{
    control::{Control, Event},
    discovery::{Announcer, BEACON_TTL, Contacts},
    files::Tree,
    os,
    profile::{Config, DEFAULT_PORT},
    store::Store,
    sync::{Outcome, sync},
    wire::{Channel, Peer, Side},
};
use anyhow::{Context, Result, anyhow};
use rand::Rng;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use std::{
    collections::BTreeMap,
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, Scope},
    time::{Duration, Instant},
};

/// How many callers can be about to prove who they are, in total and per address.
const MAX_CALLERS: usize = 32;
const MAX_CALLERS_PER_ADDRESS: usize = 4;
/// How long a round takes at least before others that wait for it hear of it.
const LONG: u64 = 10;
/// How often to look for calls that are due.
const TICK: Duration = Duration::from_secs(1);
const SAVE_INTERVAL: Duration = Duration::from_secs(60);
/// The longest pause after a round that found nothing to do.
const MAX_REST: Duration = Duration::from_secs(30);

pub struct Options {
    /// The TCP port to listen on. By default 43174, or any free one.
    pub port: Option<u16>,
    /// A device to call besides the ones discovered.
    pub connect: Option<SocketAddrV4>,
    /// The pause between the rounds this device starts with another one. It
    /// gets longer while nothing changes in a folder that takes long to look at.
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

/// A device that proved to know a secret and waits for its round.
struct Visitor {
    socket: Arc<TcpStream>,
    channel: Channel,
    peer: Peer,
}

/// Who has this device's attention.
enum Turn {
    Free,
    Waiting(Box<Visitor>),
    Busy(Instant),
}

/// Where the thread that answers callers meets the one that syncs.
struct Desk<'a> {
    control: &'a Control,
    turn: Mutex<Turn>,
    config: Mutex<Arc<Config>>,
    contacts: Mutex<Contacts>,
    callers: Mutex<Vec<(IpAddr, Arc<TcpStream>)>>,
    closed: AtomicBool,
    /// Receives a packet when the thread has to look up.
    alarm: UdpSocket,
}

/// Ends the thread at the desk along with the one that syncs, however that ends.
struct Closing<'a>(&'a Desk<'a>);

impl Drop for Closing<'_> {
    fn drop(&mut self) {
        self.0.close();
    }
}

impl Desk<'_> {
    fn config(&self) -> Arc<Config> {
        self.config.lock().unwrap().clone()
    }

    /// Takes the visitor that waits, if any. This device is busy from then on.
    fn visitor(&self) -> Option<Box<Visitor>> {
        let mut turn = self.turn.lock().unwrap();
        match std::mem::replace(&mut *turn, Turn::Free) {
            Turn::Waiting(visitor) => {
                *turn = Turn::Busy(Instant::now());
                Some(visitor)
            }
            other => {
                *turn = other;
                None
            }
        }
    }

    /// Makes this device busy, unless a visitor waits.
    fn occupy(&self) -> bool {
        let mut turn = self.turn.lock().unwrap();
        let free = matches!(*turn, Turn::Free);
        if free {
            *turn = Turn::Busy(Instant::now());
        }
        free
    }

    fn free(&self) {
        *self.turn.lock().unwrap() = Turn::Free;
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        for (_, socket) in self.callers.lock().unwrap().iter() {
            let _ = os::interrupt(socket);
        }
        if let Ok(address) = self.alarm.local_addr() {
            let _ = self.alarm.send_to(&[0], address);
        }
    }

    /// Answers calls and announces this device until the desk closes.
    fn attend<'scope>(
        &'scope self,
        scope: &'scope Scope<'scope, '_>,
        listener: &TcpListener,
        mut announcer: Announcer,
    ) {
        while !self.closed.load(Ordering::SeqCst) {
            let due = announcer.announce(&self.config(), self.control);
            if announcer.listen(&self.config(), &self.contacts, self.control) {
                self.control.ring();
            }
            loop {
                match listener.accept() {
                    Ok((socket, from)) => self.welcome(scope, socket, from),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    // The caller is gone already, or the system is short of
                    // something. Neither is a reason to stop.
                    Err(_) => {
                        thread::sleep(Duration::from_millis(100));
                        break;
                    }
                }
            }
            let left = due.saturating_duration_since(Instant::now());
            let left = Timespec {
                tv_sec: left.as_secs() as _,
                tv_nsec: left.subsec_nanos() as _,
            };
            let mut sources = vec![
                PollFd::new(listener, PollFlags::IN),
                PollFd::new(&self.alarm, PollFlags::IN),
            ];
            sources.extend(announcer.receiver().map(|r| PollFd::new(r, PollFlags::IN)));
            if poll(&mut sources, Some(&left)).is_err() {
                thread::sleep(Duration::from_millis(100));
            }
        }
    }

    // Whoever calls has to prove its identity first. That happens on a thread of
    // its own, so that a stranger cannot keep this device from syncing.
    fn welcome<'scope>(
        &'scope self,
        scope: &'scope Scope<'scope, '_>,
        socket: TcpStream,
        from: SocketAddr,
    ) {
        let socket = Arc::new(socket);
        let mut callers = self.callers.lock().unwrap();
        let same = callers.iter().filter(|(ip, _)| *ip == from.ip()).count();
        if self.closed.load(Ordering::SeqCst)
            || callers.len() >= MAX_CALLERS
            || same >= MAX_CALLERS_PER_ADDRESS
        {
            return;
        }
        callers.push((from.ip(), socket.clone()));
        drop(callers);
        scope.spawn(move || {
            let result = self.receive(&socket);
            let mut callers = self.callers.lock().unwrap();
            callers.retain(|(_, caller)| !Arc::ptr_eq(caller, &socket));
            drop(callers);
            if let Err(e) = result
                && !self.closed.load(Ordering::SeqCst)
            {
                self.control.emit(Event::CallRefused {
                    address: from.ip().to_string(),
                    reason: format!("{e:#}"),
                });
            }
        });
    }

    fn receive(&self, socket: &Arc<TcpStream>) -> Result<()> {
        let (mut channel, peer) = Channel::open(socket.clone(), Side::Responder, &self.config())?;
        let mut turn = self.turn.lock().unwrap();
        let busy = match &*turn {
            Turn::Busy(since) => since.elapsed().as_secs(),
            Turn::Waiting(_) => 0,
            Turn::Free => {
                *turn = Turn::Waiting(Box::new(Visitor {
                    socket: socket.clone(),
                    channel,
                    peer,
                }));
                drop(turn);
                self.control.ring();
                return Ok(());
            }
        };
        drop(turn);
        channel.write_json(&Some(busy))
    }
}

/// Syncs with the other devices until `control` stops it, or for one round
/// with `once`. Returns how many files of that round need the user.
pub fn run(store: &Store, options: Options, control: &Control) -> Result<usize> {
    let config = store.config()?;
    config.ensure_member()?;
    let tree = Tree::open(&config.root, config.folder_id, control)?;
    tree.recall(store.observed());
    let result = Run {
        store,
        tree: &tree,
        control,
        saved: None,
    }
    .start(options, config);
    if let Some(observed) = tree.learned() {
        store.save_observed(&observed)?;
    }
    result
}

struct Run<'a> {
    store: &'a Store,
    tree: &'a Tree<'a>,
    control: &'a Control,
    /// When the digests of the files were last saved. The first round can have
    /// read all of them, and this process may not live long.
    saved: Option<Instant>,
}

/// How long to leave a device alone after a round. Looking for changes must
/// not keep both devices busy.
fn rest(round: &Outcome) -> Duration {
    let idle = round.idle.unwrap_or_default();
    (10 * idle).min(MAX_REST)
}

enum Called {
    Synced(Outcome),
    /// The device syncs with another one, for this many seconds already.
    Busy(u64),
}

impl Run<'_> {
    fn round(&mut self, channel: Channel, peer: Peer, side: Side) -> Result<Outcome> {
        let round = sync(channel, peer, side, self.store, self.tree, self.control)?;
        if self.saved.is_none_or(|at| at.elapsed() >= SAVE_INTERVAL)
            && let Some(observed) = self.tree.learned()
        {
            self.store.save_observed(&observed)?;
            self.saved = Some(Instant::now());
        }
        let unresolved = round.unresolved;
        self.control.emit(Event::RoundCompleted { unresolved });
        Ok(round)
    }

    fn call(&mut self, address: SocketAddr, config: &Config) -> Result<Called> {
        let socket = Arc::new(connect(&address)?);
        self.control.attach(&socket)?;
        let (mut channel, peer) =
            Channel::open(socket, Side::Initiator, config).context("connecting")?;
        let busy: Option<u64> = channel.read_json().context("connecting")?;
        if let Some(seconds) = busy {
            return Ok(Called::Busy(seconds));
        }
        channel.restart_patience();
        let round = self.round(channel, peer, Side::Initiator)?;
        Ok(Called::Synced(round))
    }

    fn receive(&mut self, visitor: Visitor) -> Result<Outcome> {
        let Visitor {
            socket,
            mut channel,
            peer,
        } = visitor;
        self.control.attach(&socket)?;
        channel.restart_patience();
        channel.write_json(&None::<u64>)?;
        self.round(channel, peer, Side::Responder)
    }

    fn start(mut self, options: Options, config: Config) -> Result<usize> {
        const ONCE: Duration = Duration::from_secs(10);
        let started = Instant::now();
        if let Some(address) = options.connect.filter(|_| options.once) {
            loop {
                match self.call(address.into(), &config)? {
                    Called::Synced(round) => return Ok(round.unresolved),
                    Called::Busy(_) if started.elapsed() < ONCE => {
                        self.control.wait(Duration::from_millis(500));
                    }
                    Called::Busy(_) => anyhow::bail!(BUSY),
                }
            }
        }
        let listener = listen(options.port).context("opening the sync port")?;
        let port = listener.local_addr()?.port();
        self.control.emit(Event::Listening { port });
        let reachable = options.connect.or(config.address).is_some() || config.group.is_some();
        let announcer = Announcer::open(port, reachable, self.control)?;
        let desk = Desk {
            control: self.control,
            turn: Mutex::new(Turn::Free),
            contacts: Mutex::new(Contacts::new(config.identity())),
            config: Mutex::new(config.into()),
            callers: Mutex::default(),
            closed: AtomicBool::new(false),
            alarm: UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?,
        };
        desk.alarm.set_nonblocking(true)?;
        thread::scope(|scope| {
            scope.spawn(|| desk.attend(scope, &listener, announcer));
            let _closing = Closing(&desk);
            self.serve(&desk, &options, started, ONCE)
        })
    }

    // Rounds change the config, for example once another device removed this one.
    fn refresh(&self, desk: &Desk) -> Result<()> {
        let config = self.store.config()?;
        config.ensure_member()?;
        *desk.config.lock().unwrap() = config.into();
        desk.free();
        Ok(())
    }

    fn serve(
        &mut self,
        desk: &Desk,
        options: &Options,
        started: Instant,
        patience: Duration,
    ) -> Result<usize> {
        let control = self.control;
        let preferred = options.connect.or(desk.config().address);
        let preferred = preferred.map(SocketAddr::V4);
        // When to call an address again, and whether it answered the last time.
        let mut calls: BTreeMap<SocketAddr, (Instant, bool)> = BTreeMap::new();
        let mut last_error = None;
        while !control.stopped() {
            if let Some(visitor) = desk.visitor() {
                match self.receive(*visitor) {
                    Ok(round) if options.once => return Ok(round.unresolved),
                    Ok(round) => {
                        let mut contacts = desk.contacts.lock().unwrap();
                        contacts.called_by(&round.device, Instant::now() + rest(&round));
                    }
                    Err(e) => control.emit(Event::SessionEnded {
                        reason: format!("{e:#}"),
                    }),
                }
                self.refresh(desk)?;
            }
            let now = Instant::now();
            calls.retain(|_, (again, _)| *again > now);
            let answers =
                |address: &SocketAddr| calls.get(address).is_none_or(|(_, answered)| *answered);
            let elected = desk.contacts.lock().unwrap().elect(answers, now);
            let next = preferred
                .into_iter()
                .chain(elected)
                .find(|address| !calls.contains_key(address));
            if let Some(address) = next {
                if !desk.occupy() {
                    continue; // Whoever calls this device comes first.
                }
                let (pause, answered) = match self.call(address, &desk.config()) {
                    Ok(Called::Synced(round)) if options.once => return Ok(round.unresolved),
                    Ok(Called::Synced(round)) => (options.interval.max(rest(&round)), true),
                    Ok(Called::Busy(seconds)) => {
                        if seconds >= LONG {
                            control.emit(Event::RetryScheduled {
                                address: address.to_string(),
                                reason: BUSY.into(),
                            });
                        }
                        // Two devices that call each other must not do so in step.
                        let pause = rand::thread_rng().gen_range(1000..3000);
                        (Duration::from_millis(pause), true)
                    }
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
                self.refresh(desk)?;
                continue;
            }
            if options.once && started.elapsed() >= patience {
                return Err(last_error.unwrap_or_else(|| {
                    anyhow!("no paired device discovered; check Wi-Fi or use --connect")
                }));
            }
            // A caller, news of another device or a stop end this early.
            let next = calls.values().map(|(again, _)| *again).min();
            let left = next.map(|next| next.saturating_duration_since(Instant::now()));
            control.wait(left.map_or(TICK, |left| left.min(TICK)));
        }
        Ok(0)
    }
}

const BUSY: &str = "the other device is syncing with another one";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_rounds_that_find_nothing_make_the_pause_longer() {
        let pause = |idle: Option<u64>| {
            rest(&Outcome {
                device: [0; 32],
                unresolved: 0,
                idle: idle.map(Duration::from_millis),
            })
        };
        assert_eq!(pause(None), Duration::ZERO);
        assert_eq!(pause(Some(1500)), Duration::from_secs(15));
        assert_eq!(pause(Some(60_000)), MAX_REST);
    }
}
