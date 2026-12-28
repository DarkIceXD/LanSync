//! Exclusive profile storage and the crash-recoverable file history.
use crate::{
    files::Observed,
    model::{Entry, MISSING, Manifest},
    os,
    profile::Config,
};
use anyhow::{Context, Result};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    cell::Cell,
    collections::BTreeMap,
    fs::{self, File},
    io::{self, BufRead, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
};

const INDEX: &str = "group-index.json";
const LOG: &str = "group-index.log";
const DIGESTS: &str = "digests.json";

pub struct Store {
    pub(crate) dir: PathBuf,
    _lock: File,
    /// The saved index with everything in the log, as long as nothing adds to that.
    index: Cell<Option<Manifest>>,
}

impl Store {
    /// Opens a profile for changes or a run. Only one `Store` can hold it.
    pub fn open(dir: &Path) -> Result<Self> {
        let dir = os::private_folder(dir)?;
        let lock = os::private_file().write(true).open(dir.join("lock"))?;
        lock.try_lock()
            .context("state is in use; stop the other lansync process first")?;
        Ok(Self {
            dir,
            _lock: lock,
            index: Cell::new(None),
        })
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
            // The app keeps what it shows in a file of its own.
            if ["config.", "group-index.", "digests.", "app."]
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

    /// Records changes to files that are about to happen. If this process ends
    /// before it can commit them, their content tells which of them did.
    pub(crate) fn plan<'a>(&self, rows: impl Iterator<Item = (&'a str, &'a Entry)>) -> Result<()> {
        self.append(&lines(rows.map(|(path, entry)| (false, path, entry)))?)
    }

    /// Records changes that happened, before a receipt says so.
    pub(crate) fn commit<'a>(
        &self,
        rows: impl Iterator<Item = (&'a str, &'a Entry)>,
    ) -> Result<()> {
        self.append(&lines(rows.map(|(path, entry)| (true, path, entry)))?)
    }

    /// Records the entries at these paths, or that there are none any more.
    /// The rest of the index has to be on record already.
    // Rewriting it for every edit would take long and wear out the drive, so
    // that waits until the log is just as large.
    pub(crate) fn record(&self, index: &Manifest, paths: &[String]) -> Result<()> {
        let size = |name| fs::metadata(self.dir.join(name)).map_or(0, |file| file.len());
        let entry = |path| index.get(path).unwrap_or(&MISSING);
        let text = lines(paths.iter().map(|path| (true, path, entry(path))))?;
        match size(LOG) + text.len() as u64 > size(INDEX) {
            true => self.checkpoint(index),
            false => self.append(&text),
        }
    }

    fn append(&self, text: &[u8]) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        self.index.set(None);
        let path = self.dir.join(LOG);
        let exists = path.try_exists()?;
        let mut file = os::private_file().append(true).open(path)?;
        file.write_all(text)?;
        file.sync_all()?;
        match exists {
            true => Ok(()),
            false => self.sync_dir(),
        }
    }

    /// Keeps an index at hand that is on record with every change.
    pub(crate) fn put_index(&self, index: Manifest) {
        self.index.set(Some(index));
    }

    /// Returns the index with every change that was committed. If it was not at
    /// hand, also returns those that were only planned, as this can follow an
    /// interruption. Then nothing may add to the log before the next checkpoint.
    pub(crate) fn take_index(&self) -> Result<(Manifest, Option<Manifest>)> {
        if let Some(index) = self.index.take() {
            return Ok((index, None));
        }
        let mut index: Manifest = self.load(INDEX)?;
        let log = match File::open(self.dir.join(LOG)) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((index, None)),
            Err(e) => return Err(e.into()),
        };
        let mut planned = Manifest::new();
        let mut reader = BufReader::new(log);
        let mut row = Vec::new();
        loop {
            row.clear();
            reader.read_until(b'\n', &mut row)?;
            // A power loss can leave an incomplete final append.
            if !row.ends_with(b"\n") {
                return Ok((index, Some(planned)));
            }
            let (happened, path, entry): (bool, String, Entry) = serde_json::from_slice(&row)?;
            if !happened {
                planned.insert(path, entry);
                continue;
            }
            planned.remove(&path);
            if entry == MISSING {
                index.remove(&path);
            } else {
                index.insert(path, entry);
            }
        }
    }

    /// The digests of files that need not be read again.
    pub(crate) fn observed(&self) -> BTreeMap<String, Observed> {
        // Losing them only costs time.
        self.load(DIGESTS).unwrap_or_default()
    }

    pub(crate) fn save_observed(&self, observed: &BTreeMap<String, Observed>) -> Result<()> {
        self.save(DIGESTS, observed)
    }

    pub(crate) fn checkpoint(&self, index: &Manifest) -> Result<()> {
        self.index.set(None);
        self.save(INDEX, index)?;
        match fs::remove_file(self.dir.join(LOG)) {
            Ok(()) => self.sync_dir(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    fn save(&self, name: &str, data: &impl Serialize) -> Result<()> {
        let tmp = self.dir.join(format!("{name}.new"));
        let file = os::private_file().write(true).truncate(true).open(&tmp)?;
        let mut writer = BufWriter::new(file);
        serde_json::to_writer(&mut writer, data)?;
        writer.flush()?;
        writer.get_ref().sync_all()?;
        drop(writer);
        Ok(os::replace(&tmp, &self.dir.join(name))?)
    }

    fn load<T: DeserializeOwned>(&self, name: &str) -> Result<T> {
        let file = File::open(self.dir.join(name))
            .with_context(|| format!("opening {name} in {}", self.dir.display()))?;
        serde_json::from_reader(BufReader::new(file))
            .with_context(|| format!("{name} in {} is damaged", self.dir.display()))
    }

    fn sync_dir(&self) -> Result<()> {
        Ok(os::sync_folder(&self.dir)?)
    }
}

fn lines(rows: impl Iterator<Item = impl Serialize>) -> Result<Vec<u8>> {
    let mut text = Vec::new();
    for row in rows {
        serde_json::to_writer(&mut text, &row)?;
        text.push(b'\n');
    }
    Ok(text)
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
        let rows = |paths: &'static [&str]| paths.iter().map(|path| (*path, &entry));
        store.plan(rows(&["done", "open"]))?;
        store.commit(rows(&["done", "also done"]))?;
        File::options()
            .append(true)
            .open(store.dir.join(LOG))?
            .write_all(b"[true,\"unfinished")?;
        // Reading them must not be what makes them go away.
        for _ in 0..2 {
            let (index, planned) = store.take_index()?;
            assert_eq!(index.keys().collect::<Vec<_>>(), ["also done", "done"]);
            assert_eq!(index["done"], entry);
            assert_eq!(planned.unwrap().keys().collect::<Vec<_>>(), ["open"]);
        }
        store.checkpoint(&store.take_index()?.0)?;
        assert!(!store.dir.join(LOG).exists());
        assert!(store.take_index()?.1.is_none());
        // An index at hand must not hide what came after it.
        store.put_index(store.take_index()?.0);
        store.commit(rows(&["new"]))?;
        assert_eq!(store.take_index()?.0.len(), 3);
        Ok(())
    }

    #[test]
    fn small_changes_do_not_rewrite_the_index() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state = dir.path().join("state");
        let store = Store::open(&state)?;
        let entry = |count| model::entry(&[("a", count)], None);
        let names = (0..100).map(|i| i.to_string());
        let mut index: Manifest = names.map(|name| (name, entry(1))).collect();
        store.checkpoint(&Manifest::new())?;
        let all: Vec<_> = index.keys().cloned().collect();
        store.record(&index, &all)?;
        assert!(!store.dir.join(LOG).exists(), "saved at once");
        let saved = fs::read(store.dir.join(INDEX))?;
        index.insert("7".into(), entry(2));
        index.remove("8");
        store.record(&index, &["7".into(), "8".into()])?;
        store.put_index(index.clone());
        assert_eq!(fs::read(store.dir.join(INDEX))?, saved);
        drop(store);
        let store = Store::open(&state)?;
        assert!(store.take_index()? == (index.clone(), Some(Manifest::new())));
        // The log must not grow without end.
        for count in 3..200 {
            index.insert("7".into(), entry(count));
            store.record(&index, &["7".into()])?;
            let size = |name| fs::metadata(store.dir.join(name)).map_or(0, |file| file.len());
            assert!(size(LOG) <= size(INDEX));
        }
        assert!(store.take_index()?.0 == index);
        Ok(())
    }

    #[test]
    fn unpairing_removes_only_the_history() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(&dir.path().join("state"))?;
        store.invite(&dir.path().join("sync"), "first")?;
        for name in ["group-index.log", "digests.json", "app.json", "other.txt"] {
            fs::write(store.dir.join(name), "")?;
        }
        store.unpair()?;
        let mut left: Vec<_> = fs::read_dir(&store.dir)?
            .map(|file| file.unwrap().file_name())
            .collect();
        left.sort();
        assert_eq!(left, ["lock", "other.txt"]);
        Ok(())
    }
}
