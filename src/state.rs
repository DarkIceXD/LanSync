use anyhow::{anyhow, ensure, Context, Result};
use data_encoding::{BASE32_NOPAD, HEXLOWER};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use fs2::FileExt;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use rand::{rngs::OsRng, RngCore};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    env,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, BufWriter, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Side {
    Host,
    Guest,
}

impl Side {
    pub fn index(self) -> usize {
        if self == Self::Host {
            0
        } else {
            1
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct Pairing {
    pub secret: [u8; 16],
    pub peer: Option<[u8; 32]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_generation: Option<[u8; 16]>,
}

// Issued over a pinned invitation connection. The discovery secret locates
// the group; the creator's signature authorizes a particular Noise identity.
#[derive(Clone, Serialize, Deserialize)]
pub struct Membership {
    pub discovery_key: [u8; 32],
    authority: VerifyingKey,
    pub certificate: Signature,
}

impl Membership {
    pub fn verify(&self, identity: &[u8; 32], certificate: &Signature) -> Result<()> {
        self.authority
            .verify_strict(identity, certificate)
            .context("device is not a member of this folder")
    }
}

#[derive(Serialize, Deserialize)]
pub struct Config {
    pub root: PathBuf,
    pub side: Side,
    pub folder_id: [u8; 16],
    pub private_key: [u8; 32],
    // Keep the original pairing and its history in their 0.2 locations.
    #[serde(flatten)]
    pub primary: Pairing,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    additional: Vec<Pairing>,
    pub push: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub membership: Option<Membership>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub creator_push: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_generation: Option<[u8; 16]>,
}

impl Config {
    pub fn identity(&self) -> [u8; 32] {
        curve25519_dalek::montgomery::MontgomeryPoint::mul_base_clamped(self.private_key).to_bytes()
    }

    pub fn enroll(&self, identity: &[u8; 32]) -> Result<Membership> {
        ensure!(
            self.side == Side::Host,
            "only the invitation creator can enroll a device"
        );
        let signing = SigningKey::from_bytes(&crate::wire::key(
            &self.private_key,
            b"group membership signing",
        ));
        Ok(Membership {
            authority: signing.verifying_key(),
            discovery_key: crate::wire::key(&self.private_key, b"group discovery secret"),
            certificate: signing.sign(identity),
        })
    }

    pub fn pairings(&self) -> impl Iterator<Item = &Pairing> {
        std::iter::once(&self.primary).chain(&self.additional)
    }

    pub fn peer_count(&self) -> usize {
        self.pairings().filter(|pair| pair.peer.is_some()).count()
    }

    pub fn pending(&self) -> Option<&Pairing> {
        self.pairings().find(|pair| pair.peer.is_none())
    }

    pub fn pin(&mut self, slot: usize, remote: [u8; 32]) -> Result<()> {
        ensure!(
            !self.pairings().any(|p| p.peer == Some(remote)),
            "device is already paired"
        );
        self.pairing_mut(slot).peer = Some(remote);
        Ok(())
    }

    pub fn pairing_mut(&mut self, slot: usize) -> &mut Pairing {
        if slot == 0 {
            &mut self.primary
        } else {
            &mut self.additional[slot - 1]
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Clock {
    Pair([u64; 2]),
    Group(BTreeMap<String, u64>),
}

impl Default for Clock {
    fn default() -> Self {
        Self::Pair([0, 0])
    }
}

impl Clock {
    pub fn empty(member: Option<&str>) -> Self {
        if member.is_some() {
            Self::Group(BTreeMap::new())
        } else {
            Self::default()
        }
    }

    pub fn tick(&mut self, side: Side, member: Option<&str>) -> Result<()> {
        let count = match (self, member) {
            (Self::Pair(v), None) => &mut v[side.index()],
            (Self::Group(v), Some(id)) => v.entry(id.to_owned()).or_default(),
            _ => anyhow::bail!("unexpected clock format"),
        };
        *count = count.checked_add(1).context("version overflow")?;
        Ok(())
    }

    pub fn join(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::Pair(a), Self::Pair(b)) => Self::Pair([a[0].max(b[0]), a[1].max(b[1])]),
            (Self::Group(a), Self::Group(b)) => {
                let mut joined = a.clone();
                for (id, value) in b {
                    let current = joined.entry(id.clone()).or_default();
                    *current = (*current).max(*value);
                }
                Self::Group(joined)
            }
            _ => unreachable!("manifest clocks use the negotiated format"),
        }
    }

    pub fn valid(&self, group: bool) -> bool {
        match self {
            Self::Group(v) => {
                group && !v.is_empty() && v.iter().all(|(id, n)| *n > 0 && valid_hash(id))
            }
            Self::Pair(v) => !group && *v != [0, 0],
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub clock: Clock,
    pub hash: Option<String>,
}
pub type Manifest = BTreeMap<String, Entry>;

pub fn make_code() -> [u8; 16] {
    let mut bytes = [0; 16];
    OsRng.fill_bytes(&mut bytes);
    bytes
}
pub fn display_code(secret: &[u8; 16]) -> String {
    BASE32_NOPAD
        .encode(secret)
        .as_bytes()
        .chunks(4)
        .map(|c| std::str::from_utf8(c).unwrap())
        .collect::<Vec<_>>()
        .join("-")
}
pub fn parse_code(code: &str) -> Result<[u8; 16]> {
    let compact: String = code
        .chars()
        .filter(|c| *c != '-' && !c.is_ascii_whitespace())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    BASE32_NOPAD
        .decode(compact.as_bytes())
        .ok()
        .and_then(|v| v.try_into().ok())
        .context("expected the 26 letters and digits of the invitation")
}

pub fn compile_rules(patterns: &[String]) -> Result<GlobSet> {
    ensure!(patterns.len() <= 64, "at most 64 push rules are supported");
    let mut set = GlobSetBuilder::new();
    for pattern in patterns {
        ensure!(
            !pattern.is_empty() && pattern.len() <= 512 && !pattern.starts_with('/'),
            "invalid relative glob {pattern:?}"
        );
        set.add(
            GlobBuilder::new(pattern)
                .literal_separator(true)
                .backslash_escape(true)
                .build()?,
        );
    }
    Ok(set.build()?)
}

pub fn default_state() -> Result<PathBuf> {
    if let Some(dir) = env::var_os("XDG_STATE_HOME") {
        return Ok(PathBuf::from(dir).join("lansync"));
    }
    Ok(
        PathBuf::from(env::var_os("HOME").context("set HOME or supply --state")?)
            .join(".local/state/lansync"),
    )
}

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
    pub fn save(&self, name: &str, data: &impl Serialize) -> Result<()> {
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
    pub fn load<T: DeserializeOwned>(&self, name: &str) -> Result<T> {
        let file = File::open(self.dir.join(name))
            .with_context(|| format!("opening {name} in {}", self.dir.display()))?;
        Ok(serde_json::from_reader(BufReader::new(file))?)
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

    pub fn deliveries(&self) -> History<'_> {
        History::new(self, "deliveries")
    }

    pub fn invite_device(&self) -> Result<[u8; 16]> {
        let mut config: Config = self.load("config.json")?;
        ensure!(config.side == Side::Host, "create invitations on the host");
        if let Some(pair) = config.pending() {
            return Ok(pair.secret);
        }
        let secret = make_code();
        if config.additional.is_empty() {
            self.deliveries().checkpoint(&Manifest::new())?;
        }
        config.additional.push(Pairing {
            secret,
            peer: None,
            folder_generation: None,
        });
        self.peer_history(config.additional.len())
            .checkpoint(&Manifest::new())?;
        self.save("config.json", &config)?;
        Ok(secret)
    }
    pub fn unpair(&self) -> Result<()> {
        let config: Config = self.load("config.json")?;
        fs::remove_file(self.dir.join("config.json")).context("forgetting device pairing")?;
        File::open(&self.dir)?.sync_all()?;
        let mut names = vec!["config.json.new".to_owned()];
        for history in (0..=config.additional.len())
            .map(|slot| self.peer_history(slot))
            .chain([self.deliveries(), self.group_history()])
        {
            names.push(format!("{}.new", history.snapshot));
            names.push(history.snapshot);
            names.push(history.log);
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
    pub fn init(&self, root: &Path, side: Side, secret: [u8; 16], push: Vec<String>) -> Result<()> {
        ensure!(
            !self.dir.join("config.json").try_exists()?,
            "this state directory is already configured"
        );
        compile_rules(&push)?;
        fs::create_dir_all(root)?;
        let root = root.canonicalize()?;
        ensure!(
            !self.dir.starts_with(&root) && !root.starts_with(&self.dir),
            "choose separate, non-overlapping state and sync directories"
        );
        let pair = crate::wire::builder()?.generate_keypair()?;
        let private_key = pair
            .private
            .try_into()
            .map_err(|_| anyhow!("unexpected private key size"))?;
        let folder_id = crate::files::Tree::register(&root)?;
        self.peer_history(0).checkpoint(&Manifest::new())?;
        self.save(
            "config.json",
            &Config {
                root,
                side,
                primary: Pairing {
                    secret,
                    peer: None,
                    folder_generation: None,
                },
                private_key,
                folder_id,
                additional: Vec::new(),
                membership: None,
                creator_push: Vec::new(),
                group_generation: None,
                push,
            },
        )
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
    pub fn append_change(&self, path: &str, entry: Option<&impl Serialize>) -> Result<()> {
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
    pub fn checkpoint(&self, index: &impl Serialize) -> Result<()> {
        self.store.save(&self.snapshot, index)?;
        match fs::remove_file(self.store.dir.join(&self.log)) {
            Ok(()) => File::open(&self.store.dir)?.sync_all()?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }
    pub fn index<V: DeserializeOwned + Serialize>(&self) -> Result<BTreeMap<String, V>> {
        let mut index: BTreeMap<String, V> = self.store.load(&self.snapshot)?;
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
            let (path, entry): (String, Option<V>) = serde_json::from_slice(&row)?;
            match entry {
                Some(value) => {
                    index.insert(path, value);
                }
                None => {
                    index.remove(&path);
                }
            }
        }
        self.checkpoint(&index)?;
        Ok(index)
    }
}

pub fn valid_hash(hash: &str) -> bool {
    hash.len() == 64 && HEXLOWER.decode(hash.as_bytes()).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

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
        history.append_change("old-name", Some(&entry))?;
        OpenOptions::new()
            .append(true)
            .open(dir.join("index.log"))?
            .write_all(b"[\"unfinished")?;
        assert_eq!(history.index()?.get("old-name"), Some(&entry));
        assert_eq!(history.index()?.get("old-name"), Some(&entry));
        assert!(!dir.join("index.log").exists());
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
