//! What sync did to files and devices, in words that need no knowledge of how sync works.
use lansync::{Choice, Event};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

const LIMIT: usize = 10;

/// Sync can stay idle for days, so a time alone is ambiguous.
pub fn now() -> String {
    chrono::Local::now().format("%b %-d, %H:%M").to_string()
}

/// Names a file for people: apart from its folder, and in words if it is a second version.
pub fn file_name(path: &str) -> String {
    let name = |path: &str| path.rsplit('/').next().unwrap_or_default().to_owned();
    match Choice::parse(path) {
        Some(choice) => format!("{}’s version of {}", choice.device, name(&choice.path)),
        None => name(path),
    }
}

/// Says in which folder a file is, or nothing for the sync folder itself.
pub fn location(path: &str) -> String {
    path.rsplit_once('/')
        .map_or_else(String::new, |(folder, _)| format!("In {folder}"))
}

/// Joins the parts that are not empty.
pub fn details<const N: usize>(parts: [&str; N]) -> String {
    let parts: Vec<_> = parts.into_iter().filter(|part| !part.is_empty()).collect();
    parts.join(" · ")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Received,
    Sent,
    Deleted,
    DeletedThere,
    KeptBoth,
    Restored,
    Recovered,
    Chosen,
    ChosenThere,
    Skipped,
    Unresolved,
    Paired,
    Added,
    Removed,
}

impl Kind {
    fn is_device(self) -> bool {
        matches!(self, Self::Paired | Self::Added | Self::Removed)
    }

    /// Every round reports these again until they are settled.
    fn repeats(self) -> bool {
        matches!(self, Self::Skipped | Self::Unresolved)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub id: u64,
    #[serde(skip)]
    round: u64,
    kind: Kind,
    /// The device, or the first of the files.
    name: String,
    /// The device that the files came from or went to.
    peer: String,
    count: usize,
    time: String,
}

impl Entry {
    pub fn title(&self) -> String {
        let (name, peer) = (&self.name, &self.peer);
        let files = match self.count {
            1 => file_name(name),
            // The scan and the transfer can skip the same files, so their sum may be too high.
            _ if self.kind == Kind::Skipped => "some files".to_owned(),
            count => format!("{count} files"),
        };
        match self.kind {
            Kind::Received => format!("Received {files} from {peer}"),
            Kind::Sent => format!("Sent {files} to {peer}"),
            Kind::Deleted => format!("Deleted {files}"),
            Kind::DeletedThere => format!("Deleted {files} on {peer}"),
            Kind::KeptBoth => format!("Kept both versions of {files}"),
            Kind::Restored => format!("Restored {files}"),
            Kind::Chosen => format!("Chose a version of {files}"),
            Kind::ChosenThere => format!("Chose a version of {files} on {peer}"),
            Kind::Recovered => format!("Saved an extra copy of {files}"),
            Kind::Skipped => format!("Skipped {files} for now"),
            Kind::Unresolved => format!("Could not sync {files}"),
            Kind::Paired => format!("Paired with {name}"),
            Kind::Added => format!("{name} was added on another device"),
            Kind::Removed => format!("{name} was removed on another device"),
        }
    }

    pub fn detail(&self) -> String {
        let file = file_name(&self.name);
        let files = match self.count {
            _ if self.kind.is_device() => String::new(),
            1 => location(&self.name),
            _ if self.kind == Kind::Skipped => format!("{file} and others"),
            count => format!("{file} and {} more", count - 1),
        };
        let reason = match self.kind {
            Kind::KeptBoth => "Edited on two devices.",
            Kind::Restored => "Edited on one device and deleted on another.",
            Kind::Recovered => {
                "Changed during sync. The copy’s name starts with “lansync-recovered”."
            }
            Kind::Skipped => "Still changing. Syncs once that stops.",
            Kind::Unresolved => "Edited on two devices. Rename one version to sync it.",
            _ => "",
        };
        details([&self.time, &files, reason])
    }
}

/// The latest entries first. Files that share a round and a fate share an entry.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Activity {
    pub entries: VecDeque<Entry>,
    #[serde(skip)]
    peer: String,
    #[serde(skip)]
    round: u64,
    next_id: u64,
}

impl Activity {
    pub fn record(&mut self, event: &Event) {
        // A second version goes away once the user chose, even if it is the one to keep.
        if let Event::Removed { path } | Event::SentRemoval { path } = event
            && let Some(choice) = Choice::parse(path)
        {
            if matches!(event, Event::Removed { .. }) {
                self.add(Kind::ChosenThere, &choice.path, 1);
            }
            return; // Otherwise the choice has an entry already.
        }
        let (kind, name, count) = match event {
            Event::Received { path } => (Kind::Received, path, 1),
            Event::Sent { path } => (Kind::Sent, path, 1),
            Event::Removed { path } => (Kind::Deleted, path, 1),
            Event::SentRemoval { path } => (Kind::DeletedThere, path, 1),
            Event::ConflictResolved { path, copy } if copy.is_some() => (Kind::KeptBoth, path, 1),
            Event::ConflictResolved { path, .. } => (Kind::Restored, path, 1),
            Event::Recovered { name, .. } => (Kind::Recovered, name, 1),
            Event::Skipped { path, count } => (Kind::Skipped, path, *count),
            Event::Conflict { path, .. } => (Kind::Unresolved, path, 1),
            Event::Paired { name } => (Kind::Paired, name, 1),
            Event::DeviceAdded { name } => (Kind::Added, name, 1),
            Event::DeviceRemoved { name } => (Kind::Removed, name, 1),
            Event::RoundStarted(device) => {
                self.peer.clone_from(&device.name);
                return;
            }
            Event::Listening { .. }
            | Event::RoundCompleted { .. }
            | Event::RetryScheduled { .. }
            | Event::SessionEnded { .. } => {
                self.next_round();
                return;
            }
            // The status covers these.
            Event::Warning(_)
            | Event::Reachable(_)
            | Event::Choices(_)
            | Event::Progress(_)
            | Event::Stats(_) => return,
        };
        self.add(kind, name, count);
    }

    pub fn next_round(&mut self) {
        self.round += 1;
    }

    pub fn add(&mut self, kind: Kind, name: &str, count: usize) {
        let mut entry = Entry {
            id: self.next_id,
            round: self.round,
            kind,
            name: name.to_owned(),
            peer: self.peer.clone(),
            count,
            time: now(),
        };
        let former = self.entries.iter().position(|former| {
            former.kind == kind
                && !kind.is_device()
                && (former.round == self.round || kind.repeats())
        });
        if let Some(former) = former.and_then(|index| self.entries.remove(index)) {
            entry.id = former.id;
            if former.round == self.round {
                let again = former.name == entry.name;
                entry.count = former.count + if again { 0 } else { count };
                entry.name = former.name;
            }
        } else {
            self.next_id += 1;
        }
        self.entries.push_front(entry);
        self.entries.truncate(LIMIT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lansync::Device;

    fn shown(activity: &Activity) -> Vec<(String, String)> {
        let text = |entry: &Entry| {
            let detail = entry.detail();
            let detail = detail.strip_prefix(&entry.time).unwrap();
            (entry.title(), detail.trim_start_matches(" · ").to_owned())
        };
        activity.entries.iter().map(text).collect()
    }

    fn pair(title: &str, detail: &str) -> (String, String) {
        (title.to_owned(), detail.to_owned())
    }

    #[test]
    fn files_of_a_round_share_an_entry() {
        let mut activity = Activity::default();
        let received = |path: &str| Event::Received { path: path.into() };
        activity.record(&Event::RoundStarted(Device {
            id: "1a2b3c4d".into(),
            name: "Phone".into(),
        }));
        activity.record(&Event::Paired {
            name: "Phone".into(),
        });
        activity.record(&received("photos/2026/beach.jpg"));
        assert_eq!(
            shown(&activity),
            [
                pair("Received beach.jpg from Phone", "In photos/2026"),
                pair("Paired with Phone", "")
            ]
        );
        activity.record(&Event::Removed { path: "old".into() });
        activity.record(&received("photos/2026/city.jpg"));
        activity.record(&received("plan.txt"));
        activity.record(&Event::RoundCompleted { conflicts: 0 });
        for path in ["plan.txt", "list"] {
            activity.record(&Event::Sent { path: path.into() });
        }
        activity.record(&Event::SentRemoval { path: "new".into() });
        assert_eq!(
            shown(&activity),
            [
                pair("Deleted new on Phone", ""),
                pair("Sent 2 files to Phone", "plan.txt and 1 more"),
                pair("Received 3 files from Phone", "beach.jpg and 2 more"),
                pair("Deleted old", ""),
                pair("Paired with Phone", ""),
            ]
        );
    }

    #[test]
    fn choices_do_not_look_like_deletions() {
        let mut activity = Activity::default();
        activity.record(&Event::RoundStarted(Device {
            id: "a".into(),
            name: "Phone".into(),
        }));
        let path = "docs/notes (conflict from PC, ab12).txt".to_owned();
        activity.record(&Event::SentRemoval { path: path.clone() });
        assert!(activity.entries.is_empty());
        activity.record(&Event::Received { path: path.clone() });
        activity.record(&Event::Removed { path });
        assert_eq!(
            shown(&activity),
            [
                pair("Chose a version of notes.txt on Phone", "In docs"),
                pair("Received PC’s version of notes.txt from Phone", "In docs"),
            ]
        );
    }

    #[test]
    fn unsettled_files_and_failed_connections_do_not_pile_up() {
        let mut activity = Activity::default();
        let skipped = |path: &str, count| Event::Skipped {
            path: path.into(),
            count,
        };
        for _ in 0..50 {
            activity.record(&skipped("video.mp4", 1));
            // The transfer met the file that the scan already skipped.
            activity.record(&skipped("video.mp4", 1));
            activity.record(&Event::Conflict {
                path: "notes".into(),
                reason: "no safe name available for a conflict copy".into(),
            });
            activity.record(&Event::RetryScheduled {
                address: "192.168.1.20:43174".into(),
                reason: "the other device stopped responding".into(),
            });
        }
        let unresolved = pair(
            "Could not sync notes",
            "Edited on two devices. Rename one version to sync it.",
        );
        assert_eq!(
            shown(&activity),
            [
                unresolved.clone(),
                pair(
                    "Skipped video.mp4 for now",
                    "Still changing. Syncs once that stops."
                ),
            ]
        );
        activity.record(&skipped("a", 2));
        assert_eq!(
            shown(&activity),
            [
                pair(
                    "Skipped some files for now",
                    "a and others · Still changing. Syncs once that stops."
                ),
                unresolved,
            ]
        );
        for round in 0..50 {
            activity.record(&Event::Received {
                path: format!("file-{round}"),
            });
            activity.record(&Event::RoundCompleted { conflicts: 0 });
        }
        assert_eq!(activity.entries.len(), LIMIT);
        assert_eq!(activity.entries[0].name, "file-49");
    }
}
