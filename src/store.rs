//! Exclusive profile storage and typed, crash-recoverable journals.
use crate::{
    model::{Entry, Manifest},
    profile::Config,
};
use anyhow::{ensure, Context, Result};
use fs2::FileExt;
use serde::{de::DeserializeOwned, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, BufWriter, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};
pub struct Store {
    pub dir: PathBuf,
    _lock: File,
}

impl Store {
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
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(dir.join("lock"))?;
        lock.try_lock_exclusive()
            .context("state is in use; stop the other lansync process first")?;
        Ok(Self { dir, _lock: lock })
    }

    pub fn config(&self) -> Result<Config> {
        self.load("config.json")
    }
    pub fn save_config(&self, config: &Config) -> Result<()> {
        self.save("config.json", config)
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
        File::open(&self.dir)?.sync_all()?;
        Ok(())
    }
    fn load<T: DeserializeOwned>(&self, name: &str) -> Result<T> {
        let file = File::open(self.dir.join(name))
            .with_context(|| format!("opening {name} in {}", self.dir.display()))?;
        serde_json::from_reader(BufReader::new(file))
            .with_context(|| format!("{name} in {} is damaged", self.dir.display()))
    }
    pub fn peer_history(&self, slot: usize) -> History<'_> {
        let name = if slot == 0 {
            "index".to_owned()
        } else {
            format!("index-{slot}")
        };
        History::new(self, &name)
    }

    pub fn group_history(&self) -> History<'_> {
        History::new(self, "group-index")
    }

    pub fn unpair(&self) -> Result<()> {
        let config = self.config()?;
        fs::remove_file(self.dir.join("config.json")).context("forgetting device pairing")?;
        File::open(&self.dir)?.sync_all()?;
        // Include obsolete journals when explicitly forgetting an older profile.
        let mut names = [
            "config.json.new",
            "deliveries.json",
            "deliveries.json.new",
            "deliveries.log",
        ]
        .map(String::from)
        .to_vec();
        for (snapshot, log) in (0..config.pairings().count())
            .map(|slot| self.peer_history(slot))
            .chain([self.group_history()])
            .map(|h| (h.snapshot, h.log))
        {
            names.push(format!("{}.new", snapshot));
            names.push(snapshot);
            names.push(log);
        }
        for name in names {
            match fs::remove_file(self.dir.join(name)) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        File::open(&self.dir)?.sync_all()?;
        Ok(())
    }
}
pub struct History<'a> {
    store: &'a Store,
    snapshot: String,
    log: String,
}
impl<'a> History<'a> {
    fn new(store: &'a Store, name: &str) -> Self {
        Self {
            store,
            snapshot: format!("{name}.json"),
            log: format!("{name}.log"),
        }
    }

    // A receipt needs one durable row. The whole index is checkpointed once
    // per round, so first sync does not rewrite a growing index for every file.
    pub fn append_change(&self, path: &str, entry: &Entry) -> Result<()> {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(self.store.dir.join(&self.log))?;
        let mut row = serde_json::to_vec(&(path, entry))?;
        row.push(b'\n');
        file.write_all(&row)?;
        file.sync_all()?;
        File::open(&self.store.dir)?.sync_all()?;
        Ok(())
    }
    pub fn checkpoint(&self, index: &Manifest) -> Result<()> {
        self.store.save(&self.snapshot, index)?;
        match fs::remove_file(self.store.dir.join(&self.log)) {
            Ok(()) => File::open(&self.store.dir)?.sync_all()?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }
    pub fn recover_and_checkpoint(&self) -> Result<Manifest> {
        let mut index: Manifest = self.store.load(&self.snapshot)?;
        let log = match File::open(self.store.dir.join(&self.log)) {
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Clock, Manifest};
    use std::env;

    #[test]
    fn recovers_durable_rows_before_an_interrupted_append() -> Result<()> {
        let dir = env::temp_dir().join(format!("lansync-index-{:032x}", rand::random::<u128>()));
        let store = Store::open(&dir)?;
        store.save("index.json", &Manifest::new())?;
        let entry = Entry {
            clock: Clock::Pair([3, 2]),
            hash: None,
        };
        let history = store.peer_history(0);
        history.append_change("old-name", &entry)?;
        OpenOptions::new()
            .append(true)
            .open(dir.join("index.log"))?
            .write_all(b"[\"unfinished")?;
        assert_eq!(
            history.recover_and_checkpoint()?.get("old-name"),
            Some(&entry)
        );
        assert_eq!(
            history.recover_and_checkpoint()?.get("old-name"),
            Some(&entry)
        );
        assert!(!dir.join("index.log").exists());
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
