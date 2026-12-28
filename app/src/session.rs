//! The sync engine as the window sees it: at most one run, its status and what it did.
use crate::activity::{self, Activity, Kind};
use anyhow::{Result, ensure};
use lansync::{Choice, Control, Device, Event, Keep, Options, Profile, Progress, Store};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Display,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard},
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
        /// The files that need the user.
        unresolved: usize,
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
            Self::Waiting => "Looking for devices",
            Self::Reconnecting => "Waiting to reconnect",
            Self::Syncing(_) => "Syncing",
            Self::Synced { unresolved: 0 } => "Synced",
            Self::Synced { .. } => "Some files need attention",
            Self::Stopping => "Stopping sync",
            Self::Failed => "Sync stopped",
        }
    }
}

/// What the window shows. The part that is not skipped outlives the app.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Live {
    #[serde(skip)]
    pub status: Status,
    pub last_sync: String,
    pub activity: Activity,
    /// The files with two versions, of which the user has to choose one.
    pub choices: Vec<Choice>,
    /// The user does not want to sync for now.
    paused: bool,
    /// The TCP port that other devices reach this one on. 0 before the first run.
    #[serde(skip)]
    pub port: u16,
    /// Why the last connection failed. Only current while the status is `Reconnecting`.
    #[serde(skip)]
    pub problem: String,
    /// Why other devices may not find this one, if so.
    #[serde(skip)]
    warning: String,
    /// Why sync stopped by itself. Empty unless the status is `Failed`.
    #[serde(skip)]
    pub failure: String,
    /// Counts the devices that came and went, which changes the profile during a run.
    #[serde(skip)]
    pub device_changes: u64,
    /// The ID of the device that a round is running with.
    #[serde(skip)]
    partner: Option<String>,
    /// How many files the last round with each device could not sync.
    #[serde(skip)]
    blocked: BTreeMap<String, usize>,
    /// The IDs of the devices that this one hears or syncs with.
    #[serde(skip)]
    reachable: BTreeSet<String>,
    /// The run is too young to tell who is offline.
    #[serde(skip)]
    searching: bool,
    /// When this device last synced with each other one itself.
    synced: BTreeMap<String, String>,
}

impl Live {
    /// Says how sync with the device of this ID is going, or nothing if that is unknown.
    pub fn device_state(&self, id: &str) -> String {
        let synced = self.synced.get(id);
        if !self.status.running() || self.reachable.contains(id) {
            return match (self.status, synced) {
                (Status::Syncing(_), _) if self.partner.as_deref() == Some(id) => "Syncing".into(),
                (_, Some(time)) => format!("Synced {time}"),
                (status, None) if status.running() => "Online".into(),
                _ => String::new(),
            };
        }
        match synced {
            _ if self.searching => "Looking for it".into(),
            Some(time) => format!("Offline · Last synced {time}"),
            None => "Offline".into(),
        }
    }

    fn blocked(&self) -> usize {
        self.blocked.values().sum()
    }

    // The devices that this one lost sight of.
    fn away<'a>(&self, others: &'a [Device]) -> Vec<&'a Device> {
        let known = !self.searching
            && matches!(
                self.status,
                Status::Waiting | Status::Reconnecting | Status::Synced { .. }
            );
        let away = |device: &&Device| known && !self.reachable.contains(&device.id);
        others.iter().filter(away).collect()
    }

    /// Sums up how sync is going.
    pub fn headline(&self, others: &[Device]) -> String {
        match &*self.away(others) {
            [device] if others.len() == 1 => format!("{} is offline", device.name),
            [_, ..] if self.away(others).len() == others.len() => "Your devices are offline".into(),
            _ => self.status.label().into(),
        }
    }

    /// Says what the headline means, or what to do about it.
    pub fn explanation(&self, profile: &Profile) -> String {
        let others = &profile.others;
        let away = self.away(others);
        let alone = !away.is_empty() && away.len() == others.len();
        let mut text = match self.status {
            Status::Failed if !self.failure.is_empty() => return self.failure.clone(),
            Status::Syncing(progress) => return progress.to_string(),
            // Calls to a saved address fail for a reason worth knowing.
            Status::Reconnecting if !alone || profile.address.is_some() => {
                format!("{}. LANSync keeps trying.", self.problem)
            }
            _ if alone => "Sync goes on once LANSync is open there, on the same network.".into(),
            Status::Waiting => {
                "Open LANSync on your other device, with both on the same network.".into()
            }
            Status::Synced { unresolved: 1.. } => match (self.blocked(), self.choices.len()) {
                (1.., _) => "Some files could not sync. The recent activity says why.".into(),
                (0, 1) => "Choose a version of the file below.".into(),
                (0, _) => "Choose a version of the files below.".into(),
            },
            _ => match (others.len(), &*away) {
                (0, _) => "Start sync to connect your other device.".into(),
                (1, _) => "1 paired device".into(),
                (count, []) => format!("{count} paired devices"),
                (_, [device]) => format!("{} is offline", device.name),
                (count, away) => format!("{} of {count} devices are offline", away.len()),
            },
        };
        if !self.warning.is_empty() {
            text.push_str(&format!("\n{}", self.warning));
        }
        if !self.last_sync.is_empty() {
            text.push_str(&format!("\nLast sync {}", self.last_sync));
        }
        text
    }
}

/// The engine words its errors for the end of a command line.
pub fn sentence(message: impl Display) -> String {
    let message = format!("{message:#}");
    let mut chars = message.chars();
    chars
        .next()
        .map_or_else(String::new, |c| c.to_uppercase().chain(chars).collect())
}

const STALLED: Duration = Duration::from_secs(3);
/// How long a round proves that a device is reachable, even if its announcements do not arrive.
/// Rounds can be 30 seconds apart.
const RECENT: Duration = Duration::from_secs(45);
/// Devices announce themselves more often than this.
const SEARCH: Duration = Duration::from_secs(8);
const SAVE_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Run {
    live: Live,
    progressed: Option<Instant>,
    listening: Option<Instant>,
    /// When the last round with each device ended.
    rounds: BTreeMap<String, Instant>,
    control: Option<Arc<Control>>,
    /// The saved part of `live` as it is on disk.
    saved: String,
    saved_at: Option<Instant>,
}

pub struct Session {
    state: PathBuf,
    run: Mutex<Run>,
    ended: Condvar,
}

impl Session {
    pub fn new(state: PathBuf) -> Arc<Self> {
        // Losing this only costs the history that the window shows.
        let saved = fs::read_to_string(state.join("app.json")).unwrap_or_default();
        let mut live: Live = serde_json::from_str(&saved).unwrap_or_default();
        live.activity.next_round();
        Arc::new(Self {
            state,
            run: Mutex::new(Run {
                live,
                saved,
                ..Run::default()
            }),
            ended: Condvar::new(),
        })
    }

    fn save(&self, run: &mut Run) -> Result<()> {
        run.saved_at = Some(Instant::now());
        let text = serde_json::to_string(&run.live)?;
        if text != run.saved {
            let new = self.state.join("app.json.new");
            fs::write(&new, &text)?;
            fs::rename(new, self.state.join("app.json"))?;
            run.saved = text;
        }
        Ok(())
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
        live.searching = run.listening.is_none_or(|at| at.elapsed() < SEARCH);
        let recent = run.rounds.iter().filter(|(_, at)| at.elapsed() < RECENT);
        live.reachable.extend(recent.map(|(id, _)| id.clone()));
        live.reachable.extend(live.partner.clone());
        live
    }

    pub fn profile(&self) -> Result<Option<Profile>> {
        Profile::read(&self.state)
    }

    /// Ends the run, if any, as the app quits. It then saves what it learned
    /// about the files, unless a device that does not answer holds that up.
    #[cfg(not(target_os = "android"))]
    pub fn quit(&self) {
        const PATIENCE: Duration = Duration::from_secs(2);
        self.stop();
        let ended = self
            .ended
            .wait_timeout_while(self.lock(), PATIENCE, |run| run.control.is_some());
        drop(ended.unwrap());
    }

    /// Ends the run, if any, and changes the profile. The caller then starts another run.
    pub fn change<T>(&self, change: impl FnOnce(&Store) -> Result<T>) -> Result<T> {
        self.stop();
        let ended = self
            .ended
            .wait_while(self.lock(), |run| run.control.is_some());
        drop(ended.unwrap());
        change(&Store::open(&self.state)?)
    }

    pub fn unpair(&self) -> Result<()> {
        self.change(Store::unpair)?;
        *self.lock() = Run::default();
        Ok(())
    }

    pub fn change_folder(&self, folder: &Path) -> Result<()> {
        self.change(|store| store.change_folder(folder))?;
        let mut run = self.lock();
        // They belong to the files of the former folder.
        run.live.choices.clear();
        self.save(&mut run)
    }

    pub fn settle(&self, choice: &Choice, keep: Keep) -> Result<()> {
        self.change(|store| store.settle(choice, keep))?;
        let mut run = self.lock();
        run.live.choices.retain(|open| open != choice);
        let kind = match keep {
            Keep::Both => Kind::KeptBoth,
            _ => Kind::Chosen,
        };
        run.live.activity.add(kind, &choice.path, 1);
        self.save(&mut run)
    }

    pub fn paused(&self) -> bool {
        self.lock().live.paused
    }

    /// Ends the run until the user wants to sync again.
    pub fn pause(&self) -> Result<()> {
        self.stop();
        self.set_paused(true)
    }

    pub fn unpause(&self) -> Result<()> {
        self.set_paused(false)
    }

    // Outlives the app, so that opening it does not undo a pause.
    fn set_paused(&self, paused: bool) -> Result<()> {
        let mut run = self.lock();
        if run.live.paused == paused {
            return Ok(());
        }
        run.live.paused = paused;
        self.save(&mut run)
    }

    /// Announces a run. The platform then calls `run` on a thread that may block.
    pub fn begin(&self) -> Result<()> {
        let mut run = self.lock();
        ensure!(!run.live.status.running(), "sync is already running");
        run.live.status = Status::Starting;
        run.live.failure.clear();
        Ok(())
    }

    /// Syncs until `stop`, unless that came before this call. Reports every new
    /// status, and whether a round is running.
    pub fn run(self: &Arc<Self>, changed: impl Fn(Status, bool) + Send + Sync + 'static) {
        let control = {
            let mut run = self.lock();
            if run.live.status != Status::Starting || run.control.is_some() {
                return;
            }
            let session = self.clone();
            let control = Arc::new(Control::new(move |event| {
                if let Some((status, busy)) = session.record(&event) {
                    changed(status, busy);
                }
            }));
            run.control.insert(control).clone()
        };
        let result = Store::open(&self.state)
            .and_then(|store| lansync::run(&store, Options::default(), &control));
        let mut run = self.lock();
        run.control = None;
        self.ended.notify_all();
        run.live.status = Status::Paused;
        run.live.partner = None;
        run.live.reachable.clear();
        run.live.blocked.clear();
        run.live.warning.clear();
        if let Err(error) = result {
            run.live.status = Status::Failed;
            run.live.failure = sentence(&error);
        }
        let _ = self.save(&mut run);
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

    // Returns the status, and whether a round is running, if the event changed either.
    fn record(&self, event: &Event) -> Option<(Status, bool)> {
        let mut run = self.lock();
        let busy = run.live.partner.is_some();
        let status = run.record(event);
        let now_busy = run.live.partner.is_some();
        let changed = status.is_some() || busy != now_busy;
        let changed = changed.then_some((run.live.status, now_busy));
        // A round can report thousands of files.
        let due = run.saved_at.is_none_or(|at| at.elapsed() > SAVE_INTERVAL);
        let settled = matches!(
            event,
            Event::RoundCompleted { .. }
                | Event::RetryScheduled { .. }
                | Event::SessionEnded { .. }
        );
        if due || settled {
            let _ = self.save(&mut run);
        }
        changed
    }
}

impl Run {
    fn record(&mut self, event: &Event) -> Option<Status> {
        let run = self;
        if let Event::Progress(_) = event {
            run.progressed = Some(Instant::now());
        }
        if let Event::Listening { .. } = event {
            run.listening = Some(Instant::now());
            run.rounds.clear();
        }
        if let Event::RoundCompleted { .. } = event
            && let Some(id) = run.live.partner.clone()
        {
            run.rounds.insert(id, Instant::now());
        }
        let live = &mut run.live;
        let status = match event {
            Event::Stats(_) => return None,
            Event::Reachable(ids) => {
                live.reachable = ids.iter().cloned().collect();
                match live.status {
                    Status::Synced { .. } | Status::Reconnecting if ids.is_empty() => {
                        Status::Waiting
                    }
                    status => status,
                }
            }
            Event::Choices(open) => {
                live.choices.clone_from(open);
                live.status
            }
            Event::RoundStarted(device) => {
                live.partner = Some(device.id.clone());
                live.status
            }
            Event::RoundCompleted { unresolved } => {
                live.last_sync = activity::now();
                if let Some(id) = live.partner.take() {
                    live.synced.insert(id.clone(), live.last_sync.clone());
                    live.blocked.insert(id, *unresolved);
                }
                Status::Synced {
                    // Earlier rounds can have left some too.
                    unresolved: live.choices.len() + live.blocked(),
                }
            }
            Event::Warning(problem) => {
                live.warning = problem.iter().map(|_| event.to_string()).collect();
                live.status
            }
            Event::Progress(progress) => Status::Syncing(*progress),
            Event::Listening { port } => {
                live.port = *port;
                Status::Waiting
            }
            Event::RetryScheduled { reason, .. } | Event::SessionEnded { reason } => {
                live.problem = sentence(reason);
                live.partner = None;
                Status::Reconnecting
            }
            _ => live.status,
        };
        if let Event::Paired { .. } | Event::DeviceAdded { .. } | Event::DeviceRemoved { .. } =
            event
        {
            live.device_changes += 1;
        }
        live.activity.record(event);
        if live.status == Status::Stopping || live.status == status {
            return None;
        }
        live.status = status;
        Some(status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_states_follow_rounds_and_announcements() {
        let dir = tempfile::tempdir().unwrap();
        let session = Session::new(dir.path().into());
        let states = || ["a", "b"].map(|id| session.live().device_state(id));
        let round = |id: &str| {
            let (id, name) = (id.to_owned(), id.to_owned());
            session.record(&Event::RoundStarted(Device { id, name }));
        };
        let reachable = |ids: &[&str]| {
            session.record(&Event::Reachable(ids.iter().map(|&id| id.into()).collect()));
        };
        assert_eq!(states(), ["", ""]);
        session.record(&Event::Listening { port: 1 });
        assert_eq!(states(), ["Looking for it", "Looking for it"]);
        reachable(&["a"]);
        session.lock().listening = Instant::now().checked_sub(SEARCH);
        assert_eq!(states(), ["Online", "Offline"]);
        // A round proves more than missing announcements.
        round("b");
        session.record(&Event::Progress(Progress::default()));
        assert_eq!(states(), ["Online", "Syncing"]);
        session.record(&Event::RoundCompleted { unresolved: 0 });
        let time = session.live().last_sync;
        assert_eq!(states(), ["Online".into(), format!("Synced {time}")]);
        let past = Instant::now().checked_sub(RECENT).unwrap();
        session.lock().rounds.insert("b".into(), past);
        let lost = format!("Offline · Last synced {time}");
        assert_eq!(states(), ["Online", &lost]);
        round("a");
        session.record(&Event::SessionEnded {
            reason: "the other device stopped responding".into(),
        });
        reachable(&[]);
        assert_eq!(states(), ["Offline", &lost]);
    }

    #[test]
    fn the_headline_does_not_claim_more_than_the_devices() {
        let dir = tempfile::tempdir().unwrap();
        let session = Session::new(dir.path().join("state"));
        let store = Store::open(&dir.path().join("state")).unwrap();
        store.invite(&dir.path().join("sync"), "here").unwrap();
        drop(store);
        let mut profile = session.profile().unwrap().unwrap();
        let shown = |profile: &Profile| {
            let live = session.live();
            let text = live.explanation(profile);
            let first = text.lines().next().unwrap_or_default().to_owned();
            (live.headline(&profile.others), first)
        };
        let device = |id: &str| Device {
            id: id.into(),
            name: format!("Phone {id}"),
        };
        let settle = || session.lock().listening = Instant::now().checked_sub(SEARCH);
        let age = || session.lock().rounds.clear();
        profile.others = vec![device("a")];
        session.record(&Event::Listening { port: 1 });
        assert_eq!(shown(&profile).0, "Looking for devices");
        session.record(&Event::RoundStarted(device("a")));
        session.record(&Event::RoundCompleted { unresolved: 0 });
        settle();
        assert_eq!(shown(&profile), ("Synced".into(), "1 paired device".into()));
        age();
        let waiting = "Sync goes on once LANSync is open there, on the same network.";
        assert_eq!(
            shown(&profile),
            ("Phone a is offline".into(), waiting.into())
        );
        assert!(session.live().explanation(&profile).contains("Last sync "));
        profile.others.push(device("b"));
        assert_eq!(
            shown(&profile),
            ("Your devices are offline".into(), waiting.into())
        );
        session.record(&Event::Reachable(vec!["a".into()]));
        assert_eq!(
            shown(&profile),
            ("Synced".into(), "Phone b is offline".into())
        );
        let copy = "a (conflict from Phone a, ab12)";
        session.record(&Event::Choices(vec![Choice::parse(copy).unwrap()]));
        // The round itself found nothing new.
        session.record(&Event::RoundCompleted { unresolved: 0 });
        let choose = "Choose a version of the file below.";
        assert_eq!(
            shown(&profile),
            ("Some files need attention".into(), choose.into())
        );
        // The notification of Android only has the status.
        assert_eq!(
            session.record(&Event::Reachable(vec![])),
            Some((Status::Waiting, false))
        );
        session.record(&Event::RetryScheduled {
            address: "1.2.3.4:5".into(),
            reason: "it failed".into(),
        });
        assert_eq!(shown(&profile).1, waiting);
        profile.address = Some(lansync::parse_address("1.2.3.4").unwrap());
        assert_eq!(shown(&profile).1, "It failed. LANSync keeps trying.");
    }

    #[test]
    fn files_that_could_not_sync_and_a_failing_network_show() {
        let dir = tempfile::tempdir().unwrap();
        let session = Session::new(dir.path().join("state"));
        let store = Store::open(&dir.path().join("state")).unwrap();
        store.invite(&dir.path().join("sync"), "here").unwrap();
        drop(store);
        let profile = session.profile().unwrap().unwrap();
        let text = || session.live().explanation(&profile);
        let round = |id: &str, unresolved| {
            let started = session.record(&Event::RoundStarted(Device {
                id: id.into(),
                name: id.into(),
            }));
            assert!(started.is_some_and(|(_, busy)| busy));
            session.record(&Event::RoundCompleted { unresolved })
        };
        session.record(&Event::Listening { port: 1 });
        let attention = |unresolved| Some((Status::Synced { unresolved }, false));
        assert_eq!(round("a", 2), attention(2));
        assert!(text().starts_with("Some files could not sync."));
        // A round with another device says nothing about these.
        assert_eq!(round("b", 0), attention(2));
        assert_eq!(round("a", 0), attention(0));
        assert!(!text().contains("could not sync"));
        session.record(&Event::Warning(Some("no network".into())));
        assert!(text().contains("may not find this one: no network."));
        session.record(&Event::Warning(None));
        assert!(!text().contains("no network"));
    }

    #[test]
    fn history_and_pause_outlive_the_app() {
        let dir = tempfile::tempdir().unwrap();
        let session = Session::new(dir.path().into());
        let copy = "a (conflict from Phone, ab12)";
        for event in [
            Event::Listening { port: 1 },
            Event::RoundStarted(Device {
                id: "a".into(),
                name: "Phone".into(),
            }),
            Event::Removed { path: "old".into() },
            Event::Choices(vec![Choice::parse(copy).unwrap()]),
            Event::RoundCompleted { unresolved: 0 },
        ] {
            session.record(&event);
        }
        session.pause().unwrap();
        let before = session.live();
        let session = Session::new(dir.path().into());
        let after = session.live();
        assert!(session.paused());
        assert_eq!(after.status, Status::Paused);
        assert_eq!(after.choices, before.choices);
        assert_eq!(after.device_state("a"), before.device_state("a"));
        assert_eq!(after.activity.entries[0].title(), "Deleted old");
        // Files of a new round do not join an entry of an earlier one.
        session.record(&Event::Removed { path: "new".into() });
        assert_eq!(session.live().activity.entries.len(), 2);
        // A damaged file must not keep the app from opening.
        fs::write(dir.path().join("app.json"), "{").unwrap();
        assert!(!Session::new(dir.path().into()).paused());
    }
}
