//! Exclusive profile storage and the crash-recoverable file history.
use crate::{
    model::{Entry, Manifest},
    profile::Config,
};
use anyhow::{Context, Result, ensure};
use rustix::fs::{FlockOperation, flock};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, BufWriter, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

const INDEX: &str = "group-index.json";
const LOG: &str = "group-index.log";

pub struct Store {
    pub(crate) dir: PathBuf,
    _lock: File,
}

impl Store {
    /// Opens a profile for changes or a run. Only one `Store` can hold it.
    pub fn open(dir: &Path) -> Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        let dir = dir.canonicalize()?;
        ensure!(
            fs::metadata(&dir)?.permissions().mode() & 0o077 == 0,
            "state directory must be private (chmod 700 or choose another directory)"
        );
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(dir.join("lock"))?;
        flock(&lock, FlockOperation::NonBlockingLockExclusive)
            .context("state is in use; stop the other lansync process first")?;
        Ok(Self { dir, _lock: lock })
    }

    pub(crate) fn config(&self) -> Result<Config> {
        self.load("config.json")
    }

    pub(crate) fn save_config(&self, config: &Config) -> Result<()> {
        self.save("config.json", config)
    }

    /// Forgets the pairing and sync history. The synced files stay.
    pub fn unpair(&self) -> Result<()> {
        // Without its config the rest is unused, so remove that first.
        fs::remove_file(self.dir.join("config.json")).context("forgetting device pairing")?;
        self.sync_dir()?;
        for file in fs::read_dir(&self.dir)? {
            let file = file?;
            let name = file.file_name();
            let name = name.to_string_lossy();
            // Older versions also kept an index per invitation and a delivery log.
            // The app keeps what it shows in a file of its own.
            if [
                "config.",
                "group-index.",
                "index.",
                "index-",
                "deliveries.",
                "app.",
            ]
            .iter()
            .any(|prefix| name.starts_with(prefix))
                && [".json", ".log", ".new"]
                    .iter()
                    .any(|suffix| name.ends_with(suffix))
            {
                fs::remove_file(file.path())?;
            }
        }
        self.sync_dir()
    }

    // A receipt needs one durable row. The whole index is checkpointed once
    // per round, so first sync does not rewrite a growing index for every file.
    pub(crate) fn append_change(&self, path: &str, entry: &Entry) -> Result<()> {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(self.dir.join(LOG))?;
        let mut row = serde_json::to_vec(&(path, entry))?;
        row.push(b'\n');
        file.write_all(&row)?;
        file.sync_all()?;
        self.sync_dir()
    }

    pub(crate) fn checkpoint(&self, index: &Manifest) -> Result<()> {
        self.save(INDEX, index)?;
        match fs::remove_file(self.dir.join(LOG)) {
            Ok(()) => self.sync_dir(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    pub(crate) fn recover_and_checkpoint(&self) -> Result<Manifest> {
        let mut index: Manifest = self.load(INDEX)?;
        let log = match File::open(self.dir.join(LOG)) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(index),
            Err(e) => return Err(e.into()),
        };
        let mut reader = BufReader::new(log);
        let mut row = Vec::new();
        loop {
            row.clear();
            reader.read_until(b'\n', &mut row)?;
            // A power loss can leave an incomplete final append.
            if !row.ends_with(b"\n") {
                break;
            }
            let (path, entry): (String, Entry) = serde_json::from_slice(&row)?;
            index.insert(path, entry);
        }
        self.checkpoint(&index)?;
        Ok(index)
    }

    fn save(&self, name: &str, data: &impl Serialize) -> Result<()> {
        let tmp = self.dir.join(format!("{name}.new"));
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        let mut writer = BufWriter::new(file);
        serde_json::to_writer(&mut writer, data)?;
        writer.flush()?;
        writer.get_ref().sync_all()?;
        fs::rename(tmp, self.dir.join(name))?;
        self.sync_dir()
    }

    fn load<T: DeserializeOwned>(&self, name: &str) -> Result<T> {
        let file = File::open(self.dir.join(name))
            .with_context(|| format!("opening {name} in {}", self.dir.display()))?;
        serde_json::from_reader(BufReader::new(file))
            .with_context(|| format!("{name} in {} is damaged", self.dir.display()))
    }

    fn sync_dir(&self) -> Result<()> {
        Ok(File::open(&self.dir)?.sync_all()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model;

    #[test]
    fn recovers_durable_rows_before_an_interrupted_append() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(&dir.path().join("state"))?;
        store.checkpoint(&Manifest::new())?;
        let entry = model::entry(&[("a", 3), ("b", 2)], None);
        store.append_change("old-name", &entry)?;
        OpenOptions::new()
            .append(true)
            .open(store.dir.join(LOG))?
            .write_all(b"[\"unfinished")?;
        for _ in 0..2 {
            assert_eq!(
                store.recover_and_checkpoint()?.get("old-name"),
                Some(&entry)
            );
            assert!(!store.dir.join(LOG).exists());
        }
        Ok(())
    }

    #[test]
    fn unpairing_removes_only_the_history() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(&dir.path().join("state"))?;
        store.invite(&dir.path().join("sync"), "first")?;
        for name in ["index.json", "index-2.log", "group-index.json", "index.txt"] {
            fs::write(store.dir.join(name), "")?;
        }
        store.unpair()?;
        let mut left: Vec<_> = fs::read_dir(&store.dir)?
            .map(|file| file.unwrap().file_name())
            .collect();
        left.sort();
        assert_eq!(left, ["index.txt", "lock"]);
        Ok(())
    }
}
