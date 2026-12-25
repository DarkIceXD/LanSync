//! What a run shares with the program that started it.
use crate::{choice::Choice, profile::Device, progress::Progress};
use anyhow::{Result, ensure};
use std::{
    fmt,
    net::{Shutdown, TcpStream},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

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
    /// Until the round completes or fails, all events concern this device.
    RoundStarted(Device),
    RoundCompleted {
        conflicts: usize,
    },
    RetryScheduled {
        address: String,
        reason: String,
    },
    SessionEnded {
        reason: String,
    },
    Conflict {
        path: String,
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
    /// Files that are still changing. Each round reports them again.
    Skipped {
        /// The first of them.
        path: String,
        count: usize,
    },
    /// Another program created the file while its former version was being put back.
    Recovered {
        name: String,
        copy: String,
    },
    /// The files with two versions at the end of a round.
    Choices(Vec<Choice>),
    /// Other devices may not find this one by themselves.
    Warning(String),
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
            Self::RoundCompleted { conflicts: 0 } => write!(f, "Sync complete."),
            Self::RoundCompleted { conflicts } => {
                write!(f, "Sync complete. {conflicts} unresolved conflict(s).")
            }
            Self::RetryScheduled { address, reason } => write!(f, "Will retry {address}: {reason}"),
            Self::SessionEnded { reason } => write!(f, "Session ended: {reason}"),
            Self::Conflict { path, reason } => write!(f, "Conflict at {path:?}: {reason}."),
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
            Self::Skipped { path, count: 1 } => write!(
                f,
                "Skipped {path:?} because it is still changing. It syncs once it stops."
            ),
            Self::Skipped { path, count } => write!(
                f,
                "Skipped {count} files that are still changing, such as {path:?}. They sync once they stop."
            ),
            Self::Recovered { name, copy } => {
                write!(f, "Preserved a displaced copy of {name:?} as {copy:?}.")
            }
            Self::Choices(open) => write!(f, "{} file(s) with two versions.", open.len()),
            Self::Warning(message) => f.write_str(message),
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
}

impl Control {
    pub fn new(events: impl Fn(Event) + Send + Sync + 'static) -> Self {
        Self {
            events: Box::new(events),
            stopped: AtomicBool::new(false),
            session: Mutex::default(),
        }
    }

    /// Asks the run to end without waiting for it. Every committed file is
    /// already in the journal, so a round can end between any two steps.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        if let Some(socket) = self.session.lock().unwrap().upgrade() {
            let _ = socket.shutdown(Shutdown::Both);
        }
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

    pub(crate) fn emit(&self, event: Event) {
        // The errors a stop provokes are not worth reporting.
        let failure = matches!(
            event,
            Event::RetryScheduled { .. } | Event::SessionEnded { .. }
        );
        if !failure || !self.stopped() {
            (self.events)(event);
        }
    }
}
