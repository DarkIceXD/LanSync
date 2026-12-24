//! How far the transfers of a round are, and how fast they go.
use crate::control::{Control, Event};
use std::{
    fmt,
    time::{Duration, Instant},
};

/// Counts the content sent and received in a round together.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Progress {
    pub done: u64,
    pub total: u64,
    /// Bytes per second, or 0 while that is unknown.
    pub speed: u64,
}

impl Progress {
    pub fn percent(self) -> f32 {
        (self.done as f64 / self.total.max(1) as f64 * 100.0) as f32
    }
}

fn size(bytes: u64) -> String {
    let mut value = bytes as f64;
    let mut unit = "B";
    for larger in ["kB", "MB", "GB", "TB"] {
        // Anything above would round to 1000.
        if value < 999.5 {
            break;
        }
        value /= 1000.0;
        unit = larger;
    }
    let decimals = usize::from(unit != "B" && value < 99.95);
    format!("{value:.decimals$} {unit}")
}

impl fmt::Display for Progress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} of {}", size(self.done), size(self.total))?;
        if self.speed == 0 {
            return Ok(());
        }
        write!(f, " · {}/s", size(self.speed))?;
        match self.total.saturating_sub(self.done).div_ceil(self.speed) {
            0 => Ok(()),
            seconds @ 1..60 => write!(f, " · {seconds} s left"),
            seconds @ 60..3600 => write!(f, " · {} min left", seconds.div_ceil(60)),
            seconds => write!(
                f,
                " · {} h {} min left",
                seconds / 3600,
                seconds % 3600 / 60
            ),
        }
    }
}

/// Reports the progress of one round. Rounds that transfer for less than an
/// interval stay silent, so small edits do not flash a progress bar.
pub(crate) struct Meter<'a> {
    control: &'a Control,
    progress: Progress,
    reported: Instant,
    since_report: u64,
}

impl<'a> Meter<'a> {
    const INTERVAL: Duration = Duration::from_millis(500);

    pub fn new(control: &'a Control, total: u64) -> Self {
        Self {
            control,
            progress: Progress {
                total,
                ..Progress::default()
            },
            reported: Instant::now(),
            since_report: 0,
        }
    }

    pub fn add(&mut self, bytes: usize) {
        self.count(bytes, Instant::now());
    }

    fn count(&mut self, bytes: usize, now: Instant) {
        let progress = &mut self.progress;
        progress.done += bytes as u64;
        // A file can grow after the scan that the total is based on.
        progress.total = progress.total.max(progress.done);
        self.since_report += bytes as u64;
        let elapsed = now.duration_since(self.reported);
        if elapsed < Self::INTERVAL {
            return;
        }
        let latest = self.since_report as f64 / elapsed.as_secs_f64();
        progress.speed = match progress.speed {
            0 => latest,
            // Even out the bursts that small files and full buffers cause.
            speed => 0.7 * speed as f64 + 0.3 * latest,
        } as u64;
        self.reported = now;
        self.since_report = 0;
        self.control.emit(Event::Progress(*progress));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn describes_sizes_speed_and_remaining_time() {
        let describe = |done, total, speed| Progress { done, total, speed }.to_string();
        assert_eq!(describe(0, 999, 0), "0 B of 999 B");
        assert_eq!(describe(999_600, 99_960_000, 0), "1.0 MB of 100 MB");
        for (done, speed, expected) in [
            (
                1_200_000_000,
                45_000_000,
                "1.2 GB of 3.4 GB · 45.0 MB/s · 49 s left",
            ),
            (0, 45_000_000, "0 B of 3.4 GB · 45.0 MB/s · 2 min left"),
            (0, 450_000, "0 B of 3.4 GB · 450 kB/s · 2 h 5 min left"),
            (3_400_000_000, 45_000_000, "3.4 GB of 3.4 GB · 45.0 MB/s"),
        ] {
            assert_eq!(describe(done, 3_400_000_000, speed), expected);
        }
    }

    #[test]
    fn reports_at_intervals_and_never_exceeds_the_total() {
        let reports = Arc::new(Mutex::new(Vec::new()));
        let sink = reports.clone();
        let control = Control::new(move |event| match event {
            Event::Progress(progress) => sink.lock().unwrap().push(progress),
            other => panic!("{other:?}"),
        });
        let mut meter = Meter::new(&control, 3000);
        let start = meter.reported;
        for (bytes, at) in [
            (500, 100),
            (500, 1000),
            (1000, 1400),
            (1000, 2000),
            (500, 3000),
        ] {
            meter.count(bytes, start + Duration::from_millis(at));
        }
        let progress = |done, total, speed| Progress { done, total, speed };
        assert_eq!(
            *reports.lock().unwrap(),
            [
                progress(1000, 3000, 1000),
                progress(3000, 3000, 1300),
                progress(3500, 3500, 1060),
            ]
        );
        assert_eq!(progress(1000, 4000, 0).percent(), 25.0);
        assert_eq!(progress(0, 0, 0).percent(), 0.0);
    }
}
