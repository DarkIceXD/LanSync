use anyhow::{Context, Result, bail, ensure};
use chrono::Local;
use rustix::process::{Pid, Signal, kill_process};
use serde::Deserialize;
use std::{
    collections::VecDeque,
    ffi::OsStr,
    fs,
    io::{BufRead, BufReader, Write},
    net::SocketAddrV4,
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Condvar, Mutex, mpsc},
    thread,
};

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(crate) enum Role {
    Host,
    Guest,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(crate) struct Profile {
    pub folder: PathBuf,
    pub role: Role,
    pub invitation: Option<String>,
    #[serde(default)]
    pub peer_count: usize,
    pub push: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Live {
    pub running: bool,
    pub status: String,
    pub last_sync: String,
    pub activity: String,
    pub peers: u64,
}

struct Progress {
    pid: Option<Pid>,
    status: String,
    last_sync: String,
    activity: VecDeque<String>,
    peers: u64,
}

impl Progress {
    fn snapshot(&self) -> Live {
        Live {
            running: self.pid.is_some(),
            status: self.status.clone(),
            last_sync: self.last_sync.clone(),
            activity: self.activity.iter().cloned().collect::<Vec<_>>().join("\n"),
            peers: self.peers,
        }
    }

    fn event(&mut self, line: &str) {
        let now = Local::now().format("%H:%M:%S").to_string();
        if let Some(count) = line.strip_prefix("Sync complete. Conflicts ") {
            self.last_sync = now;
            self.status = if count == "0" {
                "Up to date"
            } else {
                "Conflicts need attention"
            }
            .into();
        } else {
            if line.starts_with("Paired with device") {
                self.peers += 1;
            } else if line.starts_with("Listening on") {
                self.status = "Waiting for peer".into();
            } else if line.starts_with("Will retry") || line.starts_with("Session ended") {
                self.status = "Waiting to reconnect".into();
            }
            self.activity.push_front(format!("{now}   {line}"));
            self.activity.truncate(30);
        }
    }
}

pub struct Session {
    engine: PathBuf,
    state: PathBuf,
    pub(crate) app_folder: Option<PathBuf>,
    // Serialize setup, start and shutdown across platform callbacks.
    closed: Mutex<bool>,
    progress: Mutex<Progress>,
    changed: Condvar,
}

impl Session {
    pub fn new(engine: PathBuf, state: PathBuf, app_folder: Option<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            engine,
            state,
            app_folder,
            closed: Mutex::new(false),
            changed: Condvar::new(),
            progress: Mutex::new(Progress {
                pid: None,
                status: "Paused".into(),
                last_sync: String::new(),
                activity: VecDeque::new(),
                peers: 0,
            }),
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
        ensure!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr).trim()
        );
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
        ensure!(
            address
                .parse::<SocketAddrV4>()
                .is_ok_and(|addr| addr.port() != 0),
            "Enter an IPv4 address and port, or leave the field blank."
        );
        let temp = tempfile::NamedTempFile::new_in(&self.state)?;
        writeln!(temp.as_file(), "{address}")?;
        temp.as_file().sync_all()?;
        temp.persist(path)?;
        Ok(())
    }

    pub fn live(&self) -> Live {
        self.progress.lock().unwrap().snapshot()
    }

    pub(crate) fn report(&self, line: &str) {
        self.progress.lock().unwrap().event(line);
        self.changed.notify_all();
    }

    #[cfg(target_os = "android")]
    pub(crate) fn wait_for_status(&self, previous: &str) -> Option<String> {
        let p = self
            .changed
            .wait_while(self.progress.lock().unwrap(), |p| {
                p.pid.is_some() && p.status == previous
            })
            .unwrap();
        p.pid.map(|_| p.status.clone())
    }

    pub fn action(
        self: &Arc<Self>,
        op: &str,
        value: &str,
        folder: &Path,
    ) -> Result<Option<PathBuf>> {
        let closed = self.closed.lock().unwrap();
        ensure!(!*closed, "LANSync has closed.");
        if op == "pause" {
            self.stop()?;
            return Ok(None);
        }
        ensure!(
            self.progress.lock().unwrap().pid.is_none(),
            "Pause sync to change settings."
        );
        match op {
            "invite" | "join" => {
                self.command(
                    &[op.as_ref(), "--".as_ref(), folder.as_os_str()],
                    (op == "join").then_some(value),
                )?;
            }
            "add-device" => {
                self.command(&[op.as_ref()], None)?;
            }
            "add-rule" | "remove-rule" => {
                let flag = if op == "add-rule" {
                    "--add"
                } else {
                    "--remove"
                };
                self.command(
                    &["rules".as_ref(), format!("{flag}={value}").as_ref()],
                    None,
                )?;
            }
            "address" => self.set_address(value)?,
            "unpair" => {
                let old = self.profile()?;
                self.command(&["unpair".as_ref()], None)?;
                self.set_address("")?;
                let mut p = self.progress.lock().unwrap();
                p.last_sync.clear();
                p.activity.clear();
                p.status = "Paused".into();
                return Ok(old.map(|p| p.folder));
            }
            "start" => {
                let profile = self.profile()?.context("Pair this device first.")?;
                let address = if profile.role == Role::Guest {
                    self.address()?
                } else {
                    String::new()
                };
                self.start(address)?;
            }
            _ => bail!("Unknown LANSync action: {op}"),
        }
        Ok(None)
    }

    fn start(self: &Arc<Self>, address: String) -> Result<()> {
        let session = Arc::clone(self);
        let (ready, result) = mpsc::sync_channel(1);
        // Linux's parent-death signal follows the spawning thread. Keep it alive until reap.
        thread::Builder::new()
            .name("lansync-engine".into())
            .spawn(move || {
                let mut cmd = session.engine();
                cmd.args(["run", "--report"])
                    .env("LANSYNC_SUPERVISOR_PID", std::process::id().to_string())
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped());
                if !address.is_empty() {
                    cmd.arg("--connect").arg(address);
                }
                let mut child = match cmd.spawn() {
                    Ok(child) => child,
                    Err(e) => {
                        let _ = ready.send(Err(e));
                        return;
                    }
                };
                let stderr = child.stderr.take().expect("piped engine diagnostics");
                {
                    let mut p = session.progress.lock().unwrap();
                    p.pid = Pid::from_raw(child.id() as i32);
                    p.status = "Looking for peer".into();
                }
                let _ = ready.send(Ok(()));
                let mut reader = BufReader::new(stderr);
                let mut line = Vec::new();
                loop {
                    line.clear();
                    match reader.read_until(b'\n', &mut line) {
                        Ok(0) => break,
                        Ok(_) => session.report(String::from_utf8_lossy(&line).trim_end()),
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) => {
                            session.report(&e.to_string());
                            let _ = child.kill();
                            break;
                        }
                    }
                }
                let mut p = session.progress.lock().unwrap();
                let ok = child
                    .wait()
                    .is_ok_and(|s| s.success() || s.signal() == Some(15));
                p.pid = None;
                p.status = if ok { "Paused" } else { "Sync stopped" }.into();
                session.changed.notify_all();
            })?;
        result.recv()??;
        Ok(())
    }

    fn stop(&self) -> Result<()> {
        let p = self.progress.lock().unwrap();
        if let Some(pid) = p.pid {
            kill_process(pid, Signal::TERM)?;
            drop(self.changed.wait_while(p, |p| p.pid.is_some()).unwrap());
        }
        Ok(())
    }

    pub fn close(&self) -> Result<()> {
        *self.closed.lock().unwrap() = true;
        self.stop()
    }
}
