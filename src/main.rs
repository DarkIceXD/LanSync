mod discovery;
mod files;
mod identity;
mod model;
mod network;
mod profile;
mod report;
mod store;
mod sync;
mod wire;

use anyhow::{ensure, Result};
use clap::{Parser, Subcommand};
use lansync_contract::ProfileRole;
use profile::{default_state, display_code, make_code, parse_code, read_profile};
use std::{
    io::{self, IsTerminal},
    net::SocketAddrV4,
    path::PathBuf,
    process::ExitCode,
    time::Duration,
};
use store::Store;

#[derive(Parser)]
#[command(
    version,
    about = "Sync a folder across devices over encrypted LAN connections"
)]
struct Cli {
    /// Private configuration directory (default: $XDG_STATE_HOME/lansync or ~/.local/state/lansync).
    #[arg(long, global = true)]
    state: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Forget this stopped device's pairing and sync history.
    Unpair,
    /// Read profile details for the GUI, including while sync is active.
    Profile {
        /// Include a pending host invitation. Only unused invitations are displayed.
        #[arg(long)]
        invitation: bool,
        /// Include the number of pinned peers.
        #[arg(long)]
        peer_count: bool,
    },
    /// Configure the first device and print a secret pairing code.
    Invite { folder: PathBuf },
    /// Print a one-device invitation for this host’s existing folder while sync is stopped.
    AddDevice,
    /// Configure a joining device. Paste the pairing code at the prompt or via stdin.
    Join { folder: PathBuf },
    /// Sync with available devices, automatically choosing a host on the LAN.
    Run {
        /// TCP listening port (default: 43174 when available).
        #[arg(long)]
        port: Option<u16>,
        /// Preferred peer address on a joining device. With --once, use only this address.
        #[arg(long, value_name = "IP:PORT")]
        connect: Option<SocketAddrV4>,
        /// Seconds between scans on the joining device.
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u64).range(1..=86400))]
        interval: u64,
        /// Exit after one sync round. Unresolved conflicts return exit status 2.
        #[arg(long)]
        once: bool,
        /// Print a completion event after each successful scan.
        #[arg(long)]
        report: bool,
        /// Write per-round timings and outgoing manifest statistics to stderr.
        #[arg(long)]
        stats: bool,
        /// Stream versioned engine events on stdout. Diagnostics remain on stderr.
        #[arg(long, value_enum, conflicts_with = "report")]
        events: Option<report::Format>,
    },
}

fn app() -> Result<usize> {
    let cli = Cli::parse();
    let state = match cli.state {
        Some(dir) => dir,
        None => default_state()?,
    };
    if let Command::Profile {
        invitation,
        peer_count,
    } = cli.command
    {
        println!(
            "{}",
            serde_json::to_string(&read_profile(&state, invitation, peer_count)?)?
        );
        return Ok(0);
    }
    let store = Store::open(&state)?;
    match cli.command {
        Command::Profile { .. } => unreachable!(),
        Command::AddDevice => println!("{}", display_code(&store.invite_device()?)),
        Command::Unpair => store.unpair()?,
        Command::Invite { folder } => {
            let secret = make_code();
            store.init(&folder, ProfileRole::Creator, secret)?;
            println!("{}", display_code(&secret));
            eprintln!(
                "Share this code privately with the other device, then run lansync run on both."
            );
        }
        Command::Join { folder } => {
            let code = if io::stdin().is_terminal() {
                rpassword::prompt_password("Pairing code: ")?
            } else {
                let mut line = String::new();
                io::stdin().read_line(&mut line)?;
                line
            };
            store.init(&folder, ProfileRole::Joined, parse_code(&code)?)?;
            eprintln!("Ready. Start lansync run on both devices to pair and sync.");
        }
        Command::Run {
            port,
            connect,
            interval,
            once,
            report,
            stats,
            events,
        } => {
            if let Ok(parent) = std::env::var("LANSYNC_SUPERVISOR_PID") {
                use rustix::process::{getppid, set_parent_process_death_signal, Signal};
                set_parent_process_death_signal(Some(Signal::TERM))?;
                ensure!(
                    getppid().map(|p| p.as_raw_nonzero().get()) == Some(parent.parse()?),
                    "GUI supervisor has exited"
                );
            }
            return network::run(
                &store,
                store.config()?,
                port,
                connect,
                Duration::from_secs(interval),
                once,
                report::Reporter {
                    events,
                    report,
                    stats,
                },
            );
        }
    }
    Ok(0)
}

fn main() -> ExitCode {
    match app() {
        Ok(0) => ExitCode::SUCCESS,
        Ok(count) => {
            eprintln!("{count} unresolved conflict(s).");
            ExitCode::from(2)
        }
        Err(e) => {
            eprintln!("lansync: {e:#}");
            ExitCode::FAILURE
        }
    }
}
