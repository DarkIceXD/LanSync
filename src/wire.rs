//! The authenticated, encrypted channel between two devices.
use crate::{
    identity::{builder, key},
    os,
    profile::Config,
};
use anyhow::{Context, Result, ensure};
use serde::{Serialize, de::DeserializeOwned};
use snow::{HandshakeState, TransportState};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::TcpStream,
    sync::{
        Arc, Mutex,
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

pub const CHUNK: usize = 48 * 1024;
const MAX_RECORD: usize = 65535;
const TAG: usize = 16;
/// How much data a record can carry.
pub const MAX_CLEAR: usize = MAX_RECORD - TAG;
/// How much data waits to be sent together.
const OUTBOX: usize = 256 * 1024;
const MAX_JSON: usize = 128 << 20;

// Tests need not wait as long.
const SECOND: Duration = Duration::from_millis(if cfg!(test) { 40 } else { 1000 });
/// How often a device shows that it is still there, whatever it is busy with.
const PULSE: Duration = SECOND.saturating_mul(5);
/// A device that says nothing for this long is gone.
const SILENCE: Duration = SECOND.saturating_mul(20);
/// How long a device may take to prove that it belongs to the group.
const PATIENCE: Duration = SECOND.saturating_mul(8);

// Devices of a group start with this record. Any other first record is the start
// of an invitation handshake.
const GROUP: &[u8] = b"lansync/group/9";
const INVITATION: &[u8] = b"lansync/invitation/9";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Initiator,
    Responder,
}

pub enum Peer {
    /// The other end of the invitation with this secret.
    Invited { secret: [u8; 16], device: [u8; 32] },
    /// A device that knows the group's secret, but may have been removed.
    Unverified([u8; 32]),
}

// Raw socket errors do not say that the reason is on the other device.
fn link_error(e: io::Error) -> anyhow::Error {
    use io::ErrorKind::*;
    let message = match e.kind() {
        UnexpectedEof | BrokenPipe | ConnectionReset | ConnectionAborted => {
            "the other device ended the session; check what it shows if this repeats"
        }
        WouldBlock | TimedOut => "the other device stopped responding",
        _ => return e.into(),
    };
    anyhow::anyhow!(message)
}

/// The receiving end of a connection.
struct Inbox {
    socket: Arc<TcpStream>,
    /// Until then, everything that is still to come has to arrive.
    deadline: Option<Instant>,
}

impl Read for Inbox {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if let Some(deadline) = self.deadline {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            self.socket.set_read_timeout(Some(left))?;
        }
        (&*self.socket).read(buffer)
    }
}

/// The sending end, which the pulse shares.
struct Outbox {
    socket: Arc<TcpStream>,
    turn: Mutex<()>,
}

impl Outbox {
    fn write(&self, bytes: &[u8]) -> Result<()> {
        let _turn = self.turn.lock().unwrap();
        // The limit applies to every part, as a slow connection is not a dead one.
        for part in bytes.chunks(OUTBOX / 8) {
            let mut left = part;
            let started = Instant::now();
            while !left.is_empty() {
                let sent = (&*self.socket).write(left).map_err(link_error)?;
                left = &left[sent..];
                // A write that runs out of time can still have sent something.
                let late = !left.is_empty() && started.elapsed() >= SILENCE;
                if sent == 0 || late {
                    return Err(link_error(io::ErrorKind::TimedOut.into()));
                }
            }
        }
        Ok(())
    }

    // An empty record needs no encryption. Whoever could forge it could just as
    // well hold back the others.
    fn pulse(&self) {
        if let Ok(_turn) = self.turn.try_lock()
            && (&*self.socket).write_all(&[0; 2]).is_err()
        {
            let _ = os::interrupt(&self.socket);
        }
    }
}

// Skips the pulses, which are empty.
fn read_record(inbox: &mut impl BufRead, buffer: &mut [u8]) -> Result<usize> {
    loop {
        let mut size = [0; 2];
        inbox.read_exact(&mut size).map_err(link_error)?;
        let size = u16::from_be_bytes(size) as usize;
        ensure!(size <= buffer.len(), "invalid encrypted record length");
        if size > 0 {
            inbox.read_exact(&mut buffer[..size]).map_err(link_error)?;
            return Ok(size);
        }
    }
}

fn handshake(
    config: &Config,
    secret: &[u8],
    side: Side,
    protocol: &[u8],
) -> Result<HandshakeState> {
    let psk = key(secret, b"handshake");
    let builder = builder()?
        .prologue(protocol)?
        .local_private_key(&config.private_key)?
        .psk(0, &psk)?;
    Ok(match side {
        Side::Initiator => builder.build_initiator()?,
        Side::Responder => builder.build_responder()?,
    })
}

// Finds the invitation whose secret opens the caller's first record.
fn match_invitation(config: &Config, record: &[u8]) -> Result<([u8; 16], HandshakeState)> {
    config.group()?;
    let mut payload = [0; 256];
    for invitation in config.invitations.iter().filter(|i| i.valid()) {
        let mut candidate = handshake(config, &invitation.secret, Side::Responder, INVITATION)?;
        if let Ok(size) = candidate.read_message(record, &mut payload) {
            ensure!(size == 0, "unexpected handshake payload");
            return Ok((invitation.secret, candidate));
        }
    }
    anyhow::bail!(
        "its pairing code is unknown or no longer valid, or it has another version of LANSync"
    )
}

pub struct Channel {
    inbox: BufReader<Inbox>,
    outbox: Arc<Outbox>,
    noise: TransportState,
    /// Encrypted records that wait to be sent together.
    waiting: Vec<u8>,
    cipher: Vec<u8>,
    clear: Vec<u8>,
    /// The pulse ends with this.
    alive: Option<mpsc::Sender<()>>,
}

impl Channel {
    pub fn open(socket: Arc<TcpStream>, side: Side, config: &Config) -> Result<(Self, Peer)> {
        // On some systems an accepted connection takes after the listener.
        socket.set_nonblocking(false)?;
        socket.set_nodelay(true)?;
        socket.set_write_timeout(Some(SILENCE))?;
        let mut inbox = BufReader::with_capacity(
            OUTBOX,
            Inbox {
                socket: socket.clone(),
                deadline: Some(Instant::now() + PATIENCE),
            },
        );
        let outbox = Outbox {
            socket,
            turn: Mutex::new(()),
        };
        let send = |body: &[u8]| {
            let size = u16::try_from(body.len())?.to_be_bytes();
            outbox.write(&[&size, body].concat())
        };
        let mut cipher = [0; 256];
        let (secret, mut hs) = match side {
            Side::Initiator => match &config.group {
                Some(group) => {
                    send(GROUP)?;
                    (None, handshake(config, &group.secret, side, GROUP)?)
                }
                None => {
                    let invitation = config.invitations.first().context("missing invitation")?;
                    let hs = handshake(config, &invitation.secret, side, INVITATION)?;
                    (Some(invitation.secret), hs)
                }
            },
            Side::Responder => {
                let size = read_record(&mut inbox, &mut cipher)?;
                if &cipher[..size] == GROUP {
                    let secret = &config.group()?.secret;
                    (None, handshake(config, secret, side, GROUP)?)
                } else {
                    let (secret, hs) = match_invitation(config, &cipher[..size])?;
                    (Some(secret), hs)
                }
            }
        };
        let mut payload = [0; 256];
        while !hs.is_handshake_finished() {
            if hs.is_my_turn() {
                let size = hs.write_message(&[], &mut cipher)?;
                send(&cipher[..size])?;
            } else {
                let size = read_record(&mut inbox, &mut cipher)?;
                ensure!(
                    hs.read_message(&cipher[..size], &mut payload)? == 0,
                    "unexpected handshake payload"
                );
            }
        }
        let device: [u8; 32] = hs
            .get_remote_static()
            .context("missing remote identity")?
            .try_into()?;
        ensure!(device != config.identity(), "connected to this device");
        let channel = Self {
            inbox,
            outbox: outbox.into(),
            noise: hs.into_transport_mode()?,
            waiting: Vec::with_capacity(OUTBOX),
            clear: vec![0; MAX_RECORD],
            cipher: vec![0; MAX_RECORD],
            alive: None,
        };
        let peer = match secret {
            Some(secret) => {
                config.check_invitation(&secret, &device)?;
                Peer::Invited { secret, device }
            }
            None => Peer::Unverified(device),
        };
        Ok((channel, peer))
    }

    /// Gives a device that still has to prove its membership the usual time for that.
    pub fn restart_patience(&mut self) {
        self.inbox.get_mut().deadline = Some(Instant::now() + PATIENCE);
    }

    /// From here on, the other device can take as long as it shows that it is there.
    pub fn trust(&mut self) -> Result<()> {
        let inbox = self.inbox.get_mut();
        inbox.deadline = None;
        inbox.socket.set_read_timeout(Some(SILENCE))?;
        let (alive, ended) = mpsc::channel();
        self.alive = Some(alive);
        let outbox = self.outbox.clone();
        thread::Builder::new().spawn(move || {
            while ended.recv_timeout(PULSE) == Err(RecvTimeoutError::Timeout) {
                outbox.pulse();
            }
        })?;
        Ok(())
    }

    /// Sends a record, but not before enough of them wait or `flush` is called.
    pub fn send(&mut self, clear: &[u8]) -> Result<()> {
        let start = self.waiting.len();
        self.waiting.resize(start + 2 + clear.len() + TAG, 0);
        let record = &mut self.waiting[start..];
        let size = self.noise.write_message(clear, &mut record[2..])?;
        record[..2].copy_from_slice(&u16::try_from(size)?.to_be_bytes());
        if self.waiting.len() + MAX_RECORD > OUTBOX {
            self.flush()?;
        }
        Ok(())
    }

    pub fn flush(&mut self) -> Result<()> {
        self.outbox.write(&self.waiting)?;
        self.waiting.clear();
        Ok(())
    }

    pub fn recv(&mut self) -> Result<&[u8]> {
        if !self.waiting.is_empty() {
            self.flush()?;
        }
        let n = read_record(&mut self.inbox, &mut self.cipher)?;
        let n = self
            .noise
            .read_message(&self.cipher[..n], &mut self.clear)?;
        Ok(&self.clear[..n])
    }

    /// Sends a value of any size. Its last record is not a full one.
    pub fn write_json(&mut self, value: &impl Serialize) -> Result<()> {
        let bytes = serde_json::to_vec(value)?;
        let (records, rest) = bytes.as_chunks::<MAX_CLEAR>();
        for record in records {
            self.send(record)?;
        }
        self.send(rest)?;
        self.flush()
    }

    pub fn read_json<T: DeserializeOwned>(&mut self) -> Result<T> {
        let mut bytes = Vec::new();
        loop {
            let record = self.recv()?;
            ensure!(bytes.len() + record.len() <= MAX_JSON, "too large a record");
            bytes.extend_from_slice(record);
            if record.len() < MAX_CLEAR {
                return Ok(serde_json::from_slice(&bytes)?);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::now, store::Store};
    use std::net::{Ipv4Addr, TcpListener};

    fn sockets() -> Result<[Arc<TcpStream>; 2]> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let caller = TcpStream::connect(listener.local_addr()?)?;
        Ok([caller.into(), listener.accept()?.0.into()])
    }

    // The configs of a device that joins another one.
    fn configs(dir: &std::path::Path) -> Result<[Config; 2]> {
        let store = |name: &str| Store::open(&dir.join(name));
        let (host, guest) = (store("host")?, store("guest")?);
        let code = host.invite(&dir.join("a"), "host")?;
        guest.join(&dir.join("b"), "guest", &code)?;
        Ok([guest.config()?, host.config()?])
    }

    fn open(configs: &[Config; 2]) -> Result<[Channel; 2]> {
        let [caller, called] = sockets()?;
        thread::scope(|scope| {
            let caller = scope.spawn(|| Channel::open(caller, Side::Initiator, &configs[0]));
            let called = Channel::open(called, Side::Responder, &configs[1])?.0;
            Ok([caller.join().unwrap()?.0, called])
        })
    }

    #[test]
    fn a_busy_device_is_waited_for_but_not_a_silent_one() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let configs = configs(dir.path())?;
        let [mut caller, mut called] = open(&configs)?;
        caller.trust()?;
        called.trust()?;
        // Values of any size arrive, also after a time without any.
        let sizes = [0, 1, MAX_CLEAR - 2, MAX_CLEAR - 1, MAX_CLEAR, 5 * MAX_CLEAR];
        let values = sizes.map(|size| "x".repeat(size));
        thread::scope(|scope| -> Result<()> {
            let sender = scope.spawn(|| -> Result<()> {
                thread::sleep(2 * SILENCE);
                values.iter().try_for_each(|value| called.write_json(value))
            });
            for value in &values {
                assert_eq!(caller.read_json::<String>()?, *value);
            }
            sender.join().unwrap()
        })?;
        called.alive = None; // As if it lost its connection.
        let started = Instant::now();
        let error = caller.recv().map(drop).unwrap_err();
        assert_eq!(error.to_string(), "the other device stopped responding");
        assert!(started.elapsed() < 2 * SILENCE);
        // Neither does sending wait for longer, once no buffer takes more.
        let error = loop {
            let started = Instant::now();
            if let Err(e) = caller.send(&[0; CHUNK]) {
                assert!(started.elapsed() < 2 * SILENCE);
                break e;
            }
        };
        assert_eq!(error.to_string(), "the other device stopped responding");
        Ok(())
    }

    #[test]
    fn a_stranger_gets_little_time() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let [_, host] = configs(dir.path())?;
        let [caller, called] = sockets()?;
        thread::scope(|scope| {
            // Bytes that arrive one by one would never exceed a limit per read.
            scope.spawn(move || {
                while (&*caller).write_all(&[0; 1]).is_ok() {
                    thread::sleep(PATIENCE / 20);
                }
            });
            let started = Instant::now();
            assert!(Channel::open(called, Side::Responder, &host).is_err());
            assert!(started.elapsed() < 2 * PATIENCE);
        });
        Ok(())
    }

    #[test]
    fn a_code_that_ran_out_opens_nothing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut configs = configs(dir.path())?;
        open(&configs)?;
        configs[1].invitations[0].expires = Some(now());
        let error = open(&configs).err().map(|e| e.to_string());
        assert!(error.is_some_and(|e| e.contains("no longer valid")));
        Ok(())
    }
}
