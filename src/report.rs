use lansync_contract::{Event, Report, EVENT_VERSION};
use std::io::{self, Write};

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Format {
    Jsonl,
}

#[derive(Clone, Copy)]
pub struct Reporter {
    pub events: Option<Format>,
    pub report: bool,
    pub stats: bool,
}

impl Reporter {
    pub fn emit(self, event: Event) {
        if self.events.is_some() {
            // A disconnected observer must not interrupt a file commit.
            let record = Report {
                version: EVENT_VERSION,
                event,
            };
            if let Ok(line) = serde_json::to_string(&record) {
                let _ = writeln!(io::stdout().lock(), "{line}");
            }
        } else if self.report || !matches!(event, Event::RoundCompleted { .. }) {
            eprintln!("{event}");
        }
    }
}
