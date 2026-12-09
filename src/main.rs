mod files;
mod network;
mod state;
mod sync;
mod wire;

use anyhow::{ensure, Result};
use clap::{Parser, Subcommand};
use state::{
    compile_rules, default_state, display_code, make_code, parse_code, Config, Side, Store,
};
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
    /// Forget this stopped device's pairing, rules, and sync history.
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
    Invite {
        folder: PathBuf,
        /// Deliver matching files one way and delete the source after acknowledgment. Repeatable.
        #[arg(long = "push", value_name = "GLOB")]
        push: Vec<String>,
    },
    /// Print a one-device invitation for this host’s existing folder while sync is stopped.
    AddDevice,
    /// Configure a joining device. Paste the pairing code at the prompt or via stdin.
    Join {
        folder: PathBuf,
        #[arg(long = "push", value_name = "GLOB")]
        push: Vec<String>,
    },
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
        /// Exit after one sync round. Conflicts return exit status 2.
        #[arg(long)]
        once: bool,
        /// Print a completion event after each successful scan.
        #[arg(long)]
        report: bool,
    },
    /// List or change this device's push rules while its sync process is stopped.
    Rules {
        #[arg(long, conflicts_with = "remove", value_name = "GLOB")]
        add: Option<String>,
        #[arg(long, value_name = "GLOB")]
        remove: Option<String>,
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
        let path = state.join("config.json");
        if !path.try_exists()? {
            println!("null");
            return Ok(0);
        }
        let config: Config = serde_json::from_reader(std::fs::File::open(path)?)?;
        let count = config.peer_count();
        let code = config
            .pending()
            .filter(|_| invitation && config.side == Side::Host);
        let mut profile = serde_json::json!({
            "folder": config.root, "role": config.side, "paired": count > 0,
            "push": config.push, "invitation": code.map(|p| display_code(&p.secret)),
        });
        if peer_count {
            profile["peer_count"] = count.into();
        }
        println!("{profile}");
        return Ok(0);
    }
    let store = Store::open(&state)?;
    match cli.command {
        Command::Profile { .. } => unreachable!(),
        Command::AddDevice => println!("{}", display_code(&store.invite_device()?)),
        Command::Unpair => store.unpair()?,
        Command::Invite { folder, push } => {
            let secret = make_code();
            store.init(&folder, Side::Host, secret, push)?;
            println!("{}", display_code(&secret));
            eprintln!(
                "Share this code privately with the other device, then run lansync run on both."
            );
        }
        Command::Join { folder, push } => {
            let code = if io::stdin().is_terminal() {
                rpassword::prompt_password("Pairing code: ")?
            } else {
                let mut line = String::new();
                io::stdin().read_line(&mut line)?;
                line
            };
            store.init(&folder, Side::Guest, parse_code(&code)?, push)?;
            eprintln!("Ready. Start lansync run on both devices to pair and sync.");
        }
        Command::Run {
            port,
            connect,
            interval,
            once,
            report,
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
                store.load("config.json")?,
                port,
                connect,
                Duration::from_secs(interval),
                once,
                report,
            );
        }
        Command::Rules { add, remove } => {
            let mut config: Config = store.load("config.json")?;
            if let Some(pattern) = add {
                if !config.push.contains(&pattern) {
                    config.push.push(pattern);
                }
                compile_rules(&config.push)?;
                store.save("config.json", &config)?;
            } else if let Some(pattern) = remove {
                ensure!(config.push.contains(&pattern), "rule does not exist");
                config.push.retain(|p| *p != pattern);
                store.save("config.json", &config)?;
            }
            if config.push.is_empty() {
                println!("No push rules.");
            }
            for rule in config.push {
                println!("{rule}");
            }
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
