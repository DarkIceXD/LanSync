//! Device identity and the profile operations of the CLI and app.
use crate::{
    choice::{Choice, Keep},
    control::Control,
    files::Tree,
    group::{Group, Introduction, clean_name, short_id},
    identity,
    model::Manifest,
    store::Store,
};
use anyhow::{Context, Result, ensure};
use data_encoding::BASE32_NOPAD;
use ed25519_dalek::SigningKey;
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    net::{Ipv4Addr, SocketAddrV4},
    path::{Path, PathBuf},
};

pub const DEFAULT_PORT: u16 = 43174;

/// A pairing code, and the identity of the device that used it.
#[derive(Serialize, Deserialize)]
pub struct Invitation {
    pub secret: [u8; 16],
    pub device: Option<[u8; 32]>,
}

#[derive(Serialize, Deserialize)]
pub struct Config {
    pub root: PathBuf,
    pub folder_id: [u8; 16],
    pub private_key: [u8; 32],
    /// Stands for this device in file versions once the folder changed. Until
    /// then, its identity does.
    pub author: Option<[u8; 32]>,
    pub name: String,
    /// Missing until this device reached the one that invited it.
    pub group: Option<Group>,
    /// The codes this device handed out, or the one it joins with.
    pub invitations: Vec<Invitation>,
    pub generation: Option<[u8; 16]>,
    /// The address to try besides the ones discovered.
    pub address: Option<SocketAddrV4>,
}

impl Config {
    pub fn identity(&self) -> [u8; 32] {
        curve25519_dalek::montgomery::MontgomeryPoint::mul_base_clamped(self.private_key).to_bytes()
    }

    /// The key that vouches for the devices this one invites.
    pub fn signing_key(&self) -> SigningKey {
        SigningKey::from_bytes(&identity::key(
            &self.private_key,
            b"group membership signing",
        ))
    }

    pub fn group(&self) -> Result<&Group> {
        self.group.as_ref().context("pair this device first")
    }

    /// Fails once another device removed this one.
    pub fn ensure_member(&self) -> Result<()> {
        let removed = |group: &Group| group.removed(&self.identity());
        ensure!(
            !self.group.as_ref().is_some_and(removed),
            "this device was removed by another one; to sync again, set it up again with a new code"
        );
        Ok(())
    }

    // The code that no device used yet, unless this device is the one to use it.
    fn unused(&self) -> Option<String> {
        self.group.as_ref()?;
        let unused = self.invitations.iter().find(|i| i.device.is_none())?;
        Some(display_code(&unused.secret))
    }
}

/// A device as shown to people.
#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub id: String,
    pub name: String,
}

/// What the app shows about a configured device.
#[derive(Clone, Debug, PartialEq)]
pub struct Profile {
    pub folder: PathBuf,
    pub this: Device,
    /// The other devices of the group.
    pub others: Vec<Device>,
    /// The unused code this device handed out.
    pub invitation: Option<String>,
    pub address: Option<SocketAddrV4>,
}

impl Profile {
    /// Config files are replaced atomically, so this is safe during a run.
    pub fn read(state: &Path) -> Result<Option<Self>> {
        let path = state.join("config.json");
        if !path.try_exists()? {
            return Ok(None);
        }
        let config: Config = serde_json::from_slice(&fs::read(&path)?)
            .with_context(|| format!("the sync profile {} is damaged", path.display()))?;
        let identity = config.identity();
        let members = config.group.iter().flat_map(|group| &group.members);
        Ok(Some(Self {
            others: members
                .filter(|member| member.device != identity)
                .map(|member| Device {
                    id: short_id(&member.device),
                    name: member.name.clone(),
                })
                .collect(),
            invitation: config.unused(),
            this: Device {
                id: short_id(&identity),
                name: config.name,
            },
            folder: config.root,
            address: config.address,
        }))
    }
}

fn display_code(secret: &[u8; 16]) -> String {
    let code = BASE32_NOPAD.encode(secret);
    let groups: Vec<_> = code
        .as_bytes()
        .chunks(4)
        .map(String::from_utf8_lossy)
        .collect();
    groups.join("-")
}

fn parse_code(code: &str) -> Result<[u8; 16]> {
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

/// Reads an IPv4 address whose port may be left out.
pub fn parse_address(text: &str) -> Result<SocketAddrV4> {
    text.parse::<Ipv4Addr>()
        .map(|ip| SocketAddrV4::new(ip, DEFAULT_PORT))
        .or_else(|_| text.parse())
        .ok()
        .filter(|address: &SocketAddrV4| address.port() != 0)
        .context("enter an IPv4 address such as 192.168.1.20")
}

pub fn default_state() -> Result<PathBuf> {
    if let Some(dir) = env::var_os("XDG_STATE_HOME") {
        return Ok(PathBuf::from(dir).join("lansync"));
    }
    let home = env::var_os("HOME").context("set HOME or supply --state")?;
    Ok(PathBuf::from(home).join(".local/state/lansync"))
}

pub fn host_name() -> String {
    let system = rustix::system::uname();
    system.nodename().to_string_lossy().into_owned()
}

impl Store {
    /// Configures the first device of a group and returns its pairing code.
    pub fn invite(&self, folder: &Path, name: &str) -> Result<String> {
        let secret = rand::random();
        let mut config = self.configure(folder, name, secret)?;
        let signing = config.signing_key();
        let introduction = Introduction {
            name: config.name.clone(),
            key: signing.verifying_key(),
        };
        config.group = Some(Group::found(config.identity(), introduction, &signing));
        self.save_config(&config)?;
        Ok(display_code(&secret))
    }

    pub fn join(&self, folder: &Path, name: &str, code: &str) -> Result<()> {
        self.save_config(&self.configure(folder, name, parse_code(code)?)?)
    }

    /// Returns the unused pairing code, or a new one once it was used.
    pub fn add_device(&self) -> Result<String> {
        let mut config = self.config()?;
        config.ensure_member()?;
        config.group()?.ensure_room()?;
        if let Some(code) = config.unused() {
            return Ok(code);
        }
        let secret = rand::random();
        config.invitations.push(Invitation {
            secret,
            device: None,
        });
        self.save_config(&config)?;
        Ok(display_code(&secret))
    }

    /// Removes the device with this ID, or a unique start of it, from the
    /// group. The other devices learn of it the next time they sync.
    pub fn remove_device(&self, id: &str) -> Result<()> {
        let mut config = self.config()?;
        config.ensure_member()?;
        let device = config.group()?.by_id(id)?.device;
        ensure!(
            device != config.identity(),
            "remove this device on another one, or forget its pairing here"
        );
        config.invitations.retain(|i| i.device != Some(device));
        if let Some(group) = &mut config.group {
            group.remove(&device);
        }
        self.save_config(&config)
    }

    pub fn set_address(&self, address: Option<SocketAddrV4>) -> Result<()> {
        let mut config = self.config()?;
        config.address = address;
        self.save_config(&config)
    }

    /// Syncs another folder with the same devices. The files of the former one
    /// stay there. Files that are already in the new one count as new, so they
    /// neither replace nor give way to what the other devices have.
    pub fn change_folder(&self, folder: &Path) -> Result<()> {
        let mut config = self.config()?;
        config.ensure_member()?;
        let root = self.create_root(folder)?;
        if root == config.root {
            return Ok(());
        }
        ensure!(
            !root.starts_with(&config.root) && !config.root.starts_with(&root),
            "the new folder and the current one must not contain each other"
        );
        let folder_id = Tree::register(&root)?;
        // The other devices know versions that this one made of files the new
        // folder lacks or has with other content. A new author makes them
        // unrelated. An interruption leaves the former folder without a part of
        // its history, but never the new one with a history that is not its own.
        config.author = Some(rand::random());
        self.save_config(&config)?;
        self.checkpoint(&Manifest::new())?;
        config.root = root;
        config.folder_id = folder_id;
        config.generation = None;
        self.save_config(&config)
    }

    /// Settles which version of a file to keep, on all devices.
    pub fn settle(&self, choice: &Choice, keep: Keep) -> Result<()> {
        let config = self.config()?;
        let control = Control::new(|_| ());
        Tree::open(&config.root, config.folder_id, &control)?.settle(choice, keep)
    }

    fn create_root(&self, root: &Path) -> Result<PathBuf> {
        fs::create_dir_all(root)?;
        let root = root.canonicalize()?;
        ensure!(
            !self.dir.starts_with(&root) && !root.starts_with(&self.dir),
            "choose separate, non-overlapping state and sync directories"
        );
        Ok(root)
    }

    // Prepares everything but the config, which marks the device as configured.
    fn configure(&self, root: &Path, name: &str, secret: [u8; 16]) -> Result<Config> {
        ensure!(
            !self.dir.join("config.json").try_exists()?,
            "this state directory is already configured"
        );
        let root = self.create_root(root)?;
        let folder_id = Tree::register(&root)?;
        self.checkpoint(&Manifest::new())?;
        Ok(Config {
            private_key: identity::generate_private_key()?,
            author: None,
            folder_id,
            root,
            name: clean_name(name),
            group: None,
            invitations: vec![Invitation {
                secret,
                device: None,
            }],
            generation: None,
            address: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_default_to_the_sync_port() {
        for (text, parsed) in [
            ("192.168.1.20", Some("192.168.1.20:43174")),
            ("192.168.1.20:5", Some("192.168.1.20:5")),
            ("192.168.1.20:0", None),
            ("999.1.1.1:1", None),
            ("", None),
        ] {
            let address = parse_address(text).ok().map(|address| address.to_string());
            assert_eq!(address.as_deref(), parsed, "{text}");
        }
    }
}
