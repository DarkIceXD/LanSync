//! Serialized configuration commands for the CLI and the local address preference.
use crate::supervisor::{Live, Supervisor, engine_error};
use anyhow::{Context, Result, bail, ensure};
use lansync_contract::{DEFAULT_PORT, Profile, ProfileRole};
use std::{
    ffi::OsStr,
    fs,
    io::Write,
    net::{Ipv4Addr, SocketAddrV4},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{Arc, Mutex},
};

pub enum Action {
    Invite(PathBuf),
    Join { folder: PathBuf, code: String },
    AddDevice,
    Address(String),
    Unpair,
    Start,
    Pause,
}

pub struct Session {
    engine: PathBuf,
    state: PathBuf,
    pub(crate) app_folder: Option<PathBuf>,
    // Serialize setup, start and shutdown across platform callbacks.
    closed: Mutex<bool>,
    pub(crate) supervisor: Arc<Supervisor>,
}

impl Session {
    pub fn new(engine: PathBuf, state: PathBuf, app_folder: Option<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            engine,
            state,
            app_folder,
            closed: Mutex::new(false),
            supervisor: Arc::default(),
        })
    }

    fn engine(&self) -> Command {
        let mut cmd = Command::new(&self.engine);
        cmd.arg("--state").arg(&self.state);
        cmd
    }

    fn command(&self, args: &[&OsStr], input: Option<&str>) -> Result<Vec<u8>> {
        let mut child = self
            .engine()
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("Could not launch the LANSync engine")?;
        let mut pipe = child.stdin.take().context("Missing engine input")?;
        let written = input.map_or(Ok(()), |code| writeln!(pipe, "{code}"));
        drop(pipe);
        let result = child.wait_with_output()?;
        if !result.status.success() {
            let stderr = String::from_utf8_lossy(&result.stderr);
            bail!(engine_error(&stderr).unwrap_or_else(|| stderr.trim().to_owned()));
        }
        written?;
        Ok(result.stdout)
    }

    pub(crate) fn profile(&self) -> Result<Option<Profile>> {
        let mut p: Option<Profile> = serde_json::from_slice(&self.command(
            &[
                "profile".as_ref(),
                "--invitation".as_ref(),
                "--peer-count".as_ref(),
            ],
            None,
        )?)?;
        if let (Some(profile), Some(app)) = (p.as_mut(), self.app_folder.as_ref())
            && let Ok(canonical) = app.canonicalize()
            && profile.folder.canonicalize().ok().as_ref() == Some(&canonical)
        {
            profile.folder = app.clone();
        }
        Ok(p)
    }

    // Keep the existing Linux settings filename across upgrades.
    pub fn address(&self) -> Result<String> {
        match fs::read_to_string(self.state.join("desktop-address")) {
            Ok(address) => Ok(address.trim().into()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            Err(e) => Err(e.into()),
        }
    }

    pub(crate) fn set_address(&self, address: &str) -> Result<()> {
        let path = self.state.join("desktop-address");
        if address.is_empty() {
            return match fs::remove_file(path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
                _ => Ok(()),
            };
        }
        let address = address
            .parse::<Ipv4Addr>()
            .map(|ip| SocketAddrV4::new(ip, DEFAULT_PORT))
            .or_else(|_| address.parse::<SocketAddrV4>())
            .ok()
            .filter(|addr| addr.port() != 0)
            .context("Enter an IPv4 address such as 192.168.1.20, or leave the field blank.")?;
        let temp = tempfile::NamedTempFile::new_in(&self.state)?;
        writeln!(temp.as_file(), "{address}")?;
        temp.as_file().sync_all()?;
        temp.persist(path)?;
        Ok(())
    }

    pub fn live(&self) -> Live {
        self.supervisor.live()
    }

    pub fn action(&self, action: Action) -> Result<Option<PathBuf>> {
        let closed = self.closed.lock().unwrap();
        ensure!(!*closed, "LANSync has closed.");
        ensure!(
            matches!(action, Action::Pause) || !self.live().status.running(),
            "Pause sync to change settings."
        );
        match action {
            Action::Pause => self.supervisor.stop()?,
            Action::Invite(folder) => {
                self.command(
                    &["invite".as_ref(), "--".as_ref(), folder.as_os_str()],
                    None,
                )?;
            }
            Action::Join { folder, code } => {
                self.command(
                    &["join".as_ref(), "--".as_ref(), folder.as_os_str()],
                    Some(&code),
                )?;
            }
            Action::AddDevice => {
                self.command(&["add-device".as_ref()], None)?;
            }
            Action::Address(value) => self.set_address(&value)?,
            Action::Unpair => {
                let old = self.profile()?;
                self.command(&["unpair".as_ref()], None)?;
                self.set_address("")?;
                self.supervisor.reset();
                return Ok(old.map(|p| p.folder));
            }
            Action::Start => {
                let profile = self.profile()?.context("Pair this device first.")?;
                let mut cmd = self.engine();
                cmd.args(["run", "--events=jsonl"]);
                if profile.role == ProfileRole::Joined {
                    let address = self.address()?;
                    if !address.is_empty() {
                        cmd.arg("--connect").arg(address);
                    }
                }
                self.supervisor.start(cmd)?;
            }
        }
        Ok(None)
    }
    pub fn close(&self) -> Result<()> {
        *self.closed.lock().unwrap() = true;
        self.supervisor.stop()
    }
}
