//! Own the child from spawn to reap. Only the versioned stdout stream drives status.
use anyhow::Result;
use chrono::Local;
use lansync_contract::{EVENT_VERSION, Event, Report};
use rustix::process::{Pid, Signal, kill_process};
use std::{
    collections::VecDeque,
    io::{BufRead, BufReader, Read},
    os::unix::process::ExitStatusExt,
    process::{Command, Stdio},
    sync::{Arc, Condvar, Mutex, mpsc},
    thread,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Status {
    #[default]
    Paused,
    Starting,
    Searching,
    Listening {
        port: u16,
    },
    Reconnecting,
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
            Self::Searching => "Looking for peer",
            Self::Listening { .. } => "Waiting for peer",
            Self::Reconnecting => "Waiting to reconnect",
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
    pub activity: String,
    // Why the engine stopped by itself. Empty unless the status is Failed.
    pub failure: String,
    // Invalidates the displayed profile when a pin commits. This is not a peer count.
    pub profile_revision: u64,
}

// The CLI prefixes its final error for terminal readers. Show it as a sentence.
pub(crate) fn engine_error(line: &str) -> Option<String> {
    let message = line.trim().strip_prefix("lansync: ")?;
    let mut chars = message.chars();
    Some(chars.next()?.to_uppercase().chain(chars).collect())
}

#[derive(Default)]
struct Progress {
    pid: Option<Pid>,
    live: Live,
    activity: VecDeque<String>,
}

impl Progress {
    fn log(&mut self, line: &str) {
        self.activity
            .push_front(format!("{}   {line}", Local::now().format("%H:%M:%S")));
        self.activity.truncate(30);
        // Materialize the text lazily on the next UI snapshot, once per burst.
        self.live.activity.clear();
    }
    fn event(&mut self, event: Event) {
        let status = match event {
            Event::RoundCompleted { conflicts } => {
                // Sync can stay idle for days, so a time alone is ambiguous.
                self.live.last_sync = Local::now().format("%b %-d, %H:%M:%S").to_string();
                Some(Status::Synced { conflicts })
            }
            Event::PeerPinned { .. } => {
                self.live.profile_revision += 1;
                None
            }
            Event::Listening { port } => Some(Status::Listening { port }),
            Event::RetryScheduled { .. } | Event::SessionEnded { .. } => Some(Status::Reconnecting),
            Event::Unknown => return,
            _ => None,
        };
        if let Some(status) = status
            && self.live.status != Status::Stopping
        {
            self.live.status = status;
        }
        if !matches!(event, Event::RoundCompleted { .. }) {
            self.log(&event.to_string());
        }
    }
}

#[derive(Default)]
pub(crate) struct Supervisor {
    progress: Mutex<Progress>,
    changed: Condvar,
}

impl Supervisor {
    pub fn live(&self) -> Live {
        let mut p = self.progress.lock().unwrap();
        if p.live.activity.is_empty() && !p.activity.is_empty() {
            p.live.activity = p.activity.make_contiguous().join("\n");
        }
        p.live.clone()
    }
    pub fn reset(&self) {
        *self.progress.lock().unwrap() = Progress::default();
    }
    pub fn report(&self, event: Event) {
        self.progress.lock().unwrap().event(event);
        self.changed.notify_all();
    }
    fn diagnostic(&self, line: &str) {
        let mut p = self.progress.lock().unwrap();
        if let Some(message) = engine_error(line) {
            p.live.failure = message;
        }
        p.log(line);
    }
    fn record(&self, line: &[u8]) {
        match serde_json::from_slice::<Report>(line) {
            Ok(Report {
                version: EVENT_VERSION,
                event,
            }) => self.report(event),
            Ok(_) => self.diagnostic("Unsupported engine event version."),
            Err(_) => self.diagnostic("Invalid engine event."),
        }
    }
    #[cfg(target_os = "android")]
    pub fn wait_for_status(&self, previous: &str) -> Option<String> {
        let p = self
            .changed
            .wait_while(self.progress.lock().unwrap(), |p| {
                p.pid.is_some() && p.live.status.label() == previous
            })
            .unwrap();
        p.pid.map(|_| p.live.status.label().into())
    }

    pub fn start(self: &Arc<Self>, mut cmd: Command) -> Result<()> {
        cmd.env("LANSYNC_SUPERVISOR_PID", std::process::id().to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let supervisor = self.clone();
        let (ready, result) = mpsc::sync_channel(1);
        {
            let mut p = self.progress.lock().unwrap();
            p.live.status = Status::Starting;
            p.live.failure.clear();
        }
        // The parent-death signal follows the spawning thread. Keep it alive until reap.
        let worker = thread::Builder::new()
            .name("lansync-engine".into())
            .spawn(move || {
                let mut child = match cmd.spawn() {
                    Ok(child) => child,
                    Err(e) => {
                        let _ = ready.send(Err(e));
                        return;
                    }
                };
                let stdout = child.stdout.take().expect("piped engine events");
                let stderr = child.stderr.take().expect("piped engine diagnostics");
                {
                    let mut p = supervisor.progress.lock().unwrap();
                    p.pid = Pid::from_raw(child.id() as i32);
                    p.live.status = Status::Searching;
                }
                let _ = ready.send(Ok(()));
                // Drain both streams concurrently so diagnostics cannot block event delivery.
                thread::scope(|scope| {
                    scope.spawn(|| {
                        if let Err(e) = lines(stderr, |line| {
                            supervisor.diagnostic(&String::from_utf8_lossy(line))
                        }) {
                            supervisor.diagnostic(&e.to_string());
                        }
                    });
                    if let Err(e) = lines(stdout, |line| supervisor.record(line)) {
                        supervisor.diagnostic(&e.to_string());
                        let _ = child.kill();
                    }
                });
                let mut p = supervisor.progress.lock().unwrap();
                let stopped = child
                    .wait()
                    .is_ok_and(|s| s.success() || s.signal() == Some(15));
                p.pid = None;
                p.live.status = if stopped {
                    p.live.failure.clear();
                    Status::Paused
                } else {
                    if p.live.failure.is_empty() {
                        p.live.failure = "The sync engine stopped unexpectedly.".into();
                    }
                    Status::Failed
                };
                supervisor.changed.notify_all();
            });
        let started = worker.map_err(anyhow::Error::from).and_then(|_| {
            result.recv()??;
            Ok(())
        });
        if started.is_err() {
            self.progress.lock().unwrap().live.status = Status::Failed;
        }
        started
    }

    pub fn stop(&self) -> Result<()> {
        let mut p = self.progress.lock().unwrap();
        if let Some(pid) = p.pid {
            kill_process(pid, Signal::TERM)?;
            p.live.status = Status::Stopping;
            drop(self.changed.wait_while(p, |p| p.pid.is_some()).unwrap());
        }
        Ok(())
    }
}

fn lines(pipe: impl Read, mut consume: impl FnMut(&[u8])) -> std::io::Result<()> {
    let mut reader = BufReader::new(pipe);
    let mut buf = Vec::new();
    while reader.read_until(b'\n', &mut buf)? != 0 {
        consume(buf.strip_suffix(b"\n").unwrap_or(&buf));
        buf.clear();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_supported_events_change_status() {
        let supervisor = Supervisor::default();
        supervisor.record(br#"{"version":1,"event":"round_completed","conflicts":3}"#);
        supervisor.record(br#"{"version":2,"event":"round_completed","conflicts":0}"#);
        supervisor.record(br#"{"version":1,"event":"future_event","extra":3}"#);
        supervisor.record(b"bad");
        supervisor.diagnostic("Paired with device test.");
        let live = supervisor.live();
        assert_eq!(live.status, Status::Synced { conflicts: 3 });
        assert_eq!(live.profile_revision, 0);
        assert!(live.activity.contains("Invalid engine event"));
    }
}
