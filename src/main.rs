use anyhow::Result;
use clap::{Parser, Subcommand};
use lansync::{Control, Event, Options, Store, default_state, parse_address, run};
use std::{
    io::{self, IsTerminal},
    net::SocketAddrV4,
    path::PathBuf,
    process::ExitCode,
    time::Duration,
};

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
    /// Configure the first device and print a secret pairing code.
    Invite { folder: PathBuf },
    /// Configure a joining device. Paste the pairing code at the prompt or via stdin.
    Join { folder: PathBuf },
    /// Print a pairing code for one more device. Run this on the first device while sync is stopped.
    AddDevice,
    /// Forget this stopped device's pairing and sync history.
    Unpair,
    /// Sync with the available devices on the LAN.
    Run {
        /// TCP listening port (default: 43174, or any free port if that is taken).
        #[arg(long)]
        port: Option<u16>,
        /// Address a joined device tries first. With --once, use only this address.
        #[arg(long, value_name = "IP[:PORT]", value_parser = parse_address)]
        connect: Option<SocketAddrV4>,
        /// Seconds between the rounds a joined device starts.
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u64).range(1..=86400))]
        interval: u64,
        /// Exit after one sync round. Unresolved conflicts return exit status 2.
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

fn app() -> Result<usize> {
    let cli = Cli::parse();
    let store = Store::open(&cli.state.map_or_else(default_state, Ok)?)?;
    match cli.command {
        Command::Invite { folder } => {
            println!("{}", store.invite(&folder)?);
            eprintln!(
                "Share this code privately with the other device, then run lansync run on both."
            );
        }
        Command::Join { folder } => {
            let code = if io::stdin().is_terminal() {
                rpassword::prompt_password("Pairing code: ")?
            } else {
                io::read_to_string(io::stdin())?
            };
            store.join(&folder, &code)?;
            eprintln!("Ready. Start lansync run on both devices to pair and sync.");
        }
        Command::AddDevice => println!("{}", store.add_device()?),
        Command::Unpair => store.unpair()?,
        Command::Run {
            port,
            connect,
            interval,
            once,
            report,
            stats,
        } => {
            let control = Control::new(move |event| {
                if match event {
                    Event::RoundCompleted { .. } => report,
                    Event::Stats(_) => stats,
                    Event::Progress(_) => false,
                    _ => true,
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
            return run(&store, options, &control);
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
