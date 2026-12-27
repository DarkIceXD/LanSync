//! What a run shares with the program that started it.
use crate::{choice::Choice, files::Changing, os, profile::Device, progress::Progress};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fmt,
    io::{self, ErrorKind},
    net::TcpStream,
    sync::{
        Arc, Condvar, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

/// Why a file does not sync for now.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Reason {
    /// Another program still changes or uses it.
    Changing,
    /// One of the devices cannot store a file with its name.
    Name,
    /// Something that the user has to look into, in words.
    Blocked(String),
}

impl Reason {
    pub(crate) fn blocked(text: &str) -> Self {
        Self::Blocked(text.to_owned())
    }

    pub(crate) fn of(error: &anyhow::Error) -> Self {
        if error.chain().any(|cause| cause.is::<Changing>()) {
            return Self::Changing;
        }
        let cause = error.chain().find_map(|cause| cause.downcast_ref());
        Self::blocked(match cause.map(io::Error::kind) {
            Some(ErrorKind::PermissionDenied) => "access was denied; check the permissions",
            Some(ErrorKind::StorageFull | ErrorKind::QuotaExceeded) => "the disk is full",
            Some(ErrorKind::ReadOnlyFilesystem) => "the drive is read-only",
            Some(ErrorKind::FileTooLarge) => "the drive cannot store a file this large",
            Some(ErrorKind::InvalidFilename) => "the name is not possible here",
            // A device passes this on to the other one.
            _ => return Self::Blocked(format!("{error:#}").chars().take(200).collect()),
        })
    }
}

/// Reports files that do not sync, together if they share the reason.
pub(crate) fn report<'a>(
    control: &Control,
    skipped: impl IntoIterator<Item = (&'a String, &'a Reason)>,
) {
    let mut reasons: BTreeMap<&Reason, (&String, usize)> = BTreeMap::new();
    for (path, reason) in skipped {
        reasons.entry(reason).or_insert((path, 0)).1 += 1;
    }
    for (reason, (path, count)) in reasons {
        control.emit(Event::Skipped {
            path: path.clone(),
            count,
            reason: reason.clone(),
        });
    }
}

#[derive(Debug)]
pub enum Event {
    Listening {
        port: u16,
    },
    /// This device joined a group, or let another one join.
    Paired {
        name: String,
    },
    /// Another device let this one join.
    DeviceAdded {
        name: String,
    },
    /// Another device removed this one.
    DeviceRemoved {
        name: String,
    },
    /// The IDs of the other devices whose announcements arrive, whenever that changes.
    Reachable(Vec<String>),
    /// Until the round completes or fails, the events about files concern this device.
    RoundStarted(Device),
    RoundCompleted {
        /// The files that need the user.
        unresolved: usize,
    },
    RetryScheduled {
        address: String,
        reason: String,
    },
    SessionEnded {
        reason: String,
    },
    /// Whoever called did not prove to belong to the group.
    CallRefused {
        address: String,
        reason: String,
    },
    ConflictResolved {
        path: String,
        copy: Option<String>,
    },
    Received {
        path: String,
    },
    Removed {
        path: String,
    },
    /// The other device has this file now.
    Sent {
        path: String,
    },
    /// The other device deleted this file as well.
    SentRemoval {
        path: String,
    },
    /// Files that did not sync. Each round reports them again.
    Skipped {
        /// The first of them.
        path: String,
        count: usize,
        reason: Reason,
    },
    /// Another program created the file while its former version was being put back.
    Recovered {
        name: String,
        copy: String,
    },
    /// The files with two versions at the end of a round.
    Choices(Vec<Choice>),
    /// Why other devices may not find this one by themselves, or nothing once they can.
    Warning(Option<String>),
    /// Repeats while a round transfers files.
    Progress(Progress),
    /// Timings and transfer sizes of a round, for benchmarks.
    Stats(serde_json::Value),
}

impl fmt::Display for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Listening { port } => write!(f, "Listening on TCP port {port}."),
            Self::Paired { name } => write!(f, "Paired with {name}."),
            Self::DeviceAdded { name } => write!(f, "{name} joined through another device."),
            Self::DeviceRemoved { name } => write!(f, "{name} was removed on another device."),
            Self::Reachable(ids) => write!(f, "Reachable devices: {}.", ids.join(", ")),
            Self::RoundStarted(device) => write!(f, "Syncing with {}.", device.name),
            Self::RoundCompleted { unresolved: 0 } => write!(f, "Sync complete."),
            Self::RoundCompleted { unresolved } => {
                write!(f, "Sync complete, except for {unresolved} file(s).")
            }
            Self::RetryScheduled { address, reason } => write!(f, "Will retry {address}: {reason}"),
            Self::SessionEnded { reason } => write!(f, "Session ended: {reason}"),
            Self::CallRefused { address, reason } => {
                write!(f, "Refused a call from {address}: {reason}")
            }
            Self::ConflictResolved {
                path,
                copy: Some(copy),
            } => write!(
                f,
                "Kept both versions of {path:?}. Saved the other edit as {copy:?}."
            ),
            Self::ConflictResolved { path, copy: None } => write!(
                f,
                "Restored {path:?} because it was edited on one device and deleted on another."
            ),
            Self::Received { path } => write!(f, "Received {path:?}."),
            Self::Removed { path } => write!(f, "Removed {path:?}."),
            Self::Sent { path } => write!(f, "Sent {path:?}."),
            Self::SentRemoval { path } => write!(f, "Removed {path:?} on the other device."),
            Self::Skipped {
                path,
                count,
                reason,
            } => match (reason, count) {
                (Reason::Changing, 1) => write!(
                    f,
                    "Skipped {path:?} because it is still changing or in use. It syncs once that stops."
                ),
                (Reason::Changing, _) => write!(
                    f,
                    "Skipped {count} files that are still changing or in use, such as {path:?}. They sync once that stops."
                ),
                (Reason::Name, _) => write!(
                    f,
                    "Skipped {count} file(s), such as {path:?}. One of the devices does not allow the name, or another one differs only in upper and lower case."
                ),
                (Reason::Blocked(text), 1) => write!(f, "Could not sync {path:?}: {text}."),
                (Reason::Blocked(text), _) => {
                    write!(f, "Could not sync {count} files, such as {path:?}: {text}.")
                }
            },
            Self::Recovered { name, copy } => {
                write!(f, "Preserved a displaced copy of {name:?} as {copy:?}.")
            }
            Self::Choices(open) => write!(f, "{} file(s) with two versions.", open.len()),
            Self::Warning(Some(problem)) => write!(
                f,
                "Other devices may not find this one: {problem}. They can connect by address."
            ),
            Self::Warning(None) => f.write_str("Other devices can find this one again."),
            Self::Progress(progress) => write!(f, "Syncing {progress}."),
            Self::Stats(stats) => write!(f, "stats {stats}"),
        }
    }
}

/// Receives the events of a run and can end it from another thread.
pub struct Control {
    events: Box<dyn Fn(Event) + Send + Sync>,
    stopped: AtomicBool,
    session: Mutex<Weak<TcpStream>>,
    /// Whether something happened that the run waits for.
    rung: Mutex<bool>,
    bell: Condvar,
}

impl Control {
    pub fn new(events: impl Fn(Event) + Send + Sync + 'static) -> Self {
        Self {
            events: Box::new(events),
            stopped: AtomicBool::new(false),
            session: Mutex::default(),
            rung: Mutex::new(false),
            bell: Condvar::new(),
        }
    }

    /// Asks the run to end without waiting for it. Every committed file is
    /// already in the journal, so a round can end between any two steps.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        if let Some(socket) = self.session.lock().unwrap().upgrade() {
            let _ = os::interrupt(&socket);
        }
        self.ring();
    }

    pub(crate) fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    pub(crate) fn check(&self) -> Result<()> {
        ensure!(!self.stopped(), "sync was stopped");
        Ok(())
    }

    // Lets `stop` interrupt a session that is waiting for its peer.
    pub(crate) fn attach(&self, socket: &Arc<TcpStream>) -> Result<()> {
        *self.session.lock().unwrap() = Arc::downgrade(socket);
        self.check()
    }

    /// Ends the current or next `wait`.
    pub(crate) fn ring(&self) {
        *self.rung.lock().unwrap() = true;
        self.bell.notify_all();
    }

    pub(crate) fn wait(&self, limit: Duration) {
        let rung = self.rung.lock().unwrap();
        let waited = self.bell.wait_timeout_while(rung, limit, |rung| !*rung);
        *waited.unwrap().0 = false;
    }

    pub(crate) fn emit(&self, event: Event) {
        // The errors a stop provokes are not worth reporting.
        let failure = matches!(
            event,
            Event::RetryScheduled { .. } | Event::SessionEnded { .. } | Event::CallRefused { .. }
        );
        if !failure || !self.stopped() {
            (self.events)(event);
        }
    }
}
