//! The sync engine as the window sees it: at most one run, its status and its log.
use anyhow::{Error, Result, ensure};
use chrono::Local;
use lansync::{Control, Event, Options, Profile, Progress, Store};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Status {
    #[default]
    Paused,
    Starting,
    Waiting,
    Reconnecting,
    Syncing(Progress),
    Synced {
        conflicts: usize,
    },
    Stopping,
    Failed,
}

impl Status {
    pub fn running(self) -> bool {
        !matches!(self, Self::Paused | Self::Failed)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Paused => "Paused",
            Self::Starting => "Starting sync",
            Self::Waiting => "Waiting for peer",
            Self::Reconnecting => "Waiting to reconnect",
            Self::Syncing(_) => "Syncing",
            Self::Synced { conflicts: 0 } => "Peer synced",
            Self::Synced { .. } => "Conflicts need attention",
            Self::Stopping => "Stopping sync",
            Self::Failed => "Sync stopped",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Live {
    pub status: Status,
    pub last_sync: String,
    pub activity: VecDeque<String>,
    /// Why sync stopped by itself. Empty unless the status is `Failed`.
    pub failure: String,
    /// Counts the devices that came and went, which changes the profile during a run.
    pub device_changes: u64,
}

/// The engine words its errors for the end of a command line.
pub fn sentence(error: &Error) -> String {
    let message = format!("{error:#}");
    let mut chars = message.chars();
    chars
        .next()
        .map_or_else(String::new, |c| c.to_uppercase().chain(chars).collect())
}

const STALLED: Duration = Duration::from_secs(3);

#[derive(Default)]
struct Run {
    live: Live,
    progressed: Option<Instant>,
    control: Option<Arc<Control>>,
}

pub struct Session {
    state: PathBuf,
    run: Mutex<Run>,
}

impl Session {
    pub fn new(state: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            state,
            run: Mutex::default(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Run> {
        self.run.lock().unwrap()
    }

    pub fn live(&self) -> Live {
        let run = self.lock();
        let mut live = run.live.clone();
        // A stalled transfer reports nothing, so its last speed must expire.
        if let Status::Syncing(progress) = &mut live.status
            && run.progressed.is_some_and(|at| at.elapsed() > STALLED)
        {
            progress.speed = 0;
        }
        live
    }

    pub fn profile(&self) -> Result<Option<Profile>> {
        Profile::read(&self.state)
    }

    /// Changes the profile while no sync is running.
    pub fn change<T>(&self, change: impl FnOnce(&Store) -> Result<T>) -> Result<T> {
        ensure!(
            !self.live().status.running(),
            "pause sync to change settings"
        );
        change(&Store::open(&self.state)?)
    }

    pub fn unpair(&self) -> Result<()> {
        self.change(Store::unpair)?;
        self.lock().live = Live::default();
        Ok(())
    }

    /// Announces a run. The platform then calls `run` on a thread that may block.
    pub fn begin(&self) -> Result<()> {
        let mut run = self.lock();
        ensure!(!run.live.status.running(), "sync is already running");
        run.live.status = Status::Starting;
        run.live.failure.clear();
        Ok(())
    }

    /// Syncs until `stop`, unless that came before this call.
    pub fn run(self: &Arc<Self>, changed: impl Fn(Status) + Send + Sync + 'static) {
        let control = {
            let mut run = self.lock();
            if run.live.status != Status::Starting || run.control.is_some() {
                return;
            }
            let session = self.clone();
            let control = Arc::new(Control::new(move |event| {
                if let Some(status) = session.record(&event) {
                    changed(status);
                }
            }));
            run.control.insert(control).clone()
        };
        let result = Store::open(&self.state)
            .and_then(|store| lansync::run(&store, Options::default(), &control));
        let mut run = self.lock();
        run.control = None;
        run.live.status = Status::Paused;
        if let Err(error) = result {
            run.live.status = Status::Failed;
            run.live.failure = sentence(&error);
        }
    }

    /// Asks the run to end. Its status is `Stopping` until it did.
    pub fn stop(&self) {
        let mut run = self.lock();
        if let Some(control) = &run.control {
            control.stop();
            run.live.status = Status::Stopping;
        } else if run.live.status.running() {
            run.live.status = Status::Paused;
        }
    }

    // Returns the status if the event changed it.
    fn record(&self, event: &Event) -> Option<Status> {
        let mut run = self.lock();
        if let Event::Progress(_) = event {
            run.progressed = Some(Instant::now());
        }
        let live = &mut run.live;
        let status = match event {
            Event::Stats(_) => return None,
            Event::RoundCompleted { conflicts } => {
                // Sync can stay idle for days, so a time alone is ambiguous.
                live.last_sync = Local::now().format("%b %-d, %H:%M:%S").to_string();
                Status::Synced {
                    conflicts: *conflicts,
                }
            }
            Event::Progress(progress) => Status::Syncing(*progress),
            Event::Listening { .. } => Status::Waiting,
            Event::RetryScheduled { .. } | Event::SessionEnded { .. } => Status::Reconnecting,
            _ => live.status,
        };
        if let Event::Paired { .. } | Event::DeviceAdded { .. } | Event::DeviceRemoved { .. } =
            event
        {
            live.device_changes += 1;
        }
        if !matches!(event, Event::RoundCompleted { .. } | Event::Progress(_)) {
            live.activity
                .push_front(format!("{}   {event}", Local::now().format("%H:%M:%S")));
            live.activity.truncate(30);
        }
        if live.status == Status::Stopping || live.status == status {
            return None;
        }
        live.status = status;
        Some(status)
    }
}
