use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use lansync::{
    Control, Event, Options, Profile, Store, default_state, host_name, parse_address, run,
};
use std::{
    collections::{HashMap, HashSet},
    io::{self, IsTerminal},
    net::SocketAddrV4,
    path::PathBuf,
    process::ExitCode,
    sync::Mutex,
    time::Duration,
};

#[derive(Parser)]
#[command(
    version,
    about = "Sync a folder across devices over encrypted LAN connections"
)]
struct Cli {
    /// Private configuration directory (default: $XDG_STATE_HOME/lansync or ~/.local/state/lansync, on Windows %LOCALAPPDATA%\lansync).
    #[arg(long, global = true)]
    state: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Configure the first device and print a secret pairing code.
    Invite {
        folder: PathBuf,
        /// What the other devices call this one (default: the host name).
        #[arg(long)]
        name: Option<String>,
    },
    /// Configure a joining device. Paste the pairing code at the prompt or via stdin.
    Join {
        folder: PathBuf,
        /// What the other devices call this one (default: the host name).
        #[arg(long)]
        name: Option<String>,
    },
    /// Print a pairing code for one more device. Run this on any paired device while sync is stopped.
    AddDevice,
    /// Make the unused pairing code useless. Run this while sync is stopped.
    CancelCode,
    /// List the ID and name of every device, starting with this one.
    Devices,
    /// Stop syncing with a device. Run this on any other device while sync is stopped.
    RemoveDevice {
        /// The device's ID as listed by `lansync devices`.
        id: String,
    },
    /// Sync another folder with the same devices. Run this while sync is stopped. The files of the former folder stay there.
    ChangeFolder { folder: PathBuf },
    /// Forget this stopped device's pairing and sync history.
    Unpair,
    /// Sync with the available devices on the LAN.
    Run {
        /// TCP listening port (default: 43174, or any free port if that is taken).
        #[arg(long)]
        port: Option<u16>,
        /// Address to call besides the devices found on the LAN. With --once, use only this address.
        #[arg(long, value_name = "IP[:PORT]", value_parser = parse_address)]
        connect: Option<SocketAddrV4>,
        /// Seconds between the rounds this device starts with another one. While nothing changes in a large folder, this can grow to 30.
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u64).range(1..=86400))]
        interval: u64,
        /// Exit after one sync round. Files that need your attention return exit status 2.
        #[arg(long)]
        once: bool,
        /// Report every completed round.
        #[arg(long)]
        report: bool,
        /// Report timings and manifest sizes of every round.
        #[arg(long)]
        stats: bool,
    },
}

/// Remembers the problems on display, as every round reports them again.
#[derive(Default)]
struct Problems {
    /// The device that the current round is with.
    device: String,
    /// What did not sync in the current round, and in the last one with each device.
    current: HashSet<String>,
    last: HashMap<String, HashSet<String>>,
    /// Why there was no round.
    errors: HashSet<String>,
}

impl Problems {
    /// Returns whether an event is news.
    fn note(&mut self, event: &Event) -> bool {
        match event {
            Event::RoundStarted(device) => {
                self.device = device.id.clone();
                self.current.clear();
            }
            Event::RoundCompleted { .. } => {
                let current = std::mem::take(&mut self.current);
                self.last.insert(self.device.clone(), current);
                self.errors.clear();
            }
            Event::Skipped { .. } => {
                let text = event.to_string();
                let last = self.last.get(&self.device);
                let known = last.is_some_and(|last| last.contains(&text));
                return self.current.insert(text) && !known;
            }
            Event::RetryScheduled { .. }
            | Event::SessionEnded { .. }
            | Event::CallRefused { .. } => return self.errors.insert(event.to_string()),
            _ => (),
        }
        true
    }
}

fn app() -> Result<usize> {
    let cli = Cli::parse();
    let state = cli.state.map_or_else(default_state, Ok)?;
    let store = || Store::open(&state);
    match cli.command {
        Command::Invite { folder, name } => {
            println!(
                "{}",
                store()?.invite(&folder, &name.unwrap_or_else(host_name))?
            );
            eprintln!(
                "Share this code privately with the other device within 24 hours, then run lansync run on both."
            );
        }
        Command::Join { folder, name } => {
            let store = store()?;
            let code = if io::stdin().is_terminal() {
                rpassword::prompt_password("Pairing code: ")?
            } else {
                io::read_to_string(io::stdin())?
            };
            store.join(&folder, &name.unwrap_or_else(host_name), &code)?;
            eprintln!("Ready. Start lansync run on both devices to pair and sync.");
        }
        Command::AddDevice => println!("{}", store()?.add_device()?),
        Command::CancelCode => store()?.cancel_invitation()?,
        // Reading the profile also works while another process syncs.
        Command::Devices => {
            let profile = Profile::read(&state)?.context("set up this device first")?;
            println!("{}  {} (this device)", profile.this.id, profile.this.name);
            for device in profile.others {
                println!("{}  {}", device.id, device.name);
            }
        }
        Command::RemoveDevice { id } => store()?.remove_device(&id)?,
        Command::ChangeFolder { folder } => store()?.change_folder(&folder)?,
        Command::Unpair => store()?.unpair()?,
        Command::Run {
            port,
            connect,
            interval,
            once,
            report,
            stats,
        } => {
            let problems = Mutex::new(Problems::default());
            let control = Control::new(move |event| {
                let news = problems.lock().unwrap().note(&event);
                if match event {
                    Event::RoundCompleted { .. } => report,
                    Event::Stats(_) => stats,
                    Event::Progress(_)
                    | Event::Reachable(_)
                    | Event::RoundStarted(_)
                    | Event::Choices(_) => false,
                    _ => news,
                } {
                    eprintln!("{event}");
                }
            });
            let options = Options {
                port,
                connect,
                interval: Duration::from_secs(interval),
                once,
            };
            return run(&store()?, options, &control);
        }
    }
    Ok(0)
}

fn main() -> ExitCode {
    match app() {
        Ok(0) => ExitCode::SUCCESS,
        Ok(count) => {
            eprintln!("{count} file(s) did not sync.");
            ExitCode::from(2)
        }
        Err(e) => {
            eprintln!("lansync: {e:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lansync::{Device, Reason};

    #[test]
    fn a_problem_that_stays_is_news_only_once() {
        let mut problems = Problems::default();
        let mut round = |device: &str, paths: &[&str]| {
            let id = device.to_owned();
            problems.note(&Event::RoundStarted(Device {
                name: id.clone(),
                id,
            }));
            let news = paths.iter().map(|path| {
                problems.note(&Event::Skipped {
                    path: (*path).to_owned(),
                    count: 1,
                    reason: Reason::Changing,
                })
            });
            let news: Vec<_> = news.collect();
            problems.note(&Event::RoundCompleted { unresolved: 0 });
            news
        };
        assert_eq!(round("a", &["x"]), [true]);
        assert_eq!(round("a", &["x", "y"]), [false, true]);
        assert_eq!(round("b", &["x"]), [true]);
        assert_eq!(round("a", &["y"]), [false]);
        // It is news again once it was gone.
        assert_eq!(round("a", &["x"]), [true]);
        let mut fail = || {
            problems.note(&Event::SessionEnded {
                reason: "gone".into(),
            })
        };
        assert_eq!((fail(), fail()), (true, false));
        problems.note(&Event::RoundCompleted { unresolved: 0 });
        assert!(problems.note(&Event::SessionEnded {
            reason: "gone".into()
        }));
    }
}
