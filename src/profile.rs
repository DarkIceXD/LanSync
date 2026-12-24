//! Device identity, group membership and the profile operations of the CLI and app.
use crate::{files::Tree, identity, store::Store};
use anyhow::{Context, Result, ensure};
use data_encoding::BASE32_NOPAD;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    net::{Ipv4Addr, SocketAddrV4},
    path::{Path, PathBuf},
};

pub const DEFAULT_PORT: u16 = 43174;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Role {
    /// Created the group and invites its devices.
    #[serde(rename = "Host")]
    Creator,
    #[serde(rename = "Guest")]
    Joined,
}

/// One invitation, and the identity of the device that used it.
#[derive(Serialize, Deserialize)]
pub struct Pairing {
    pub secret: [u8; 16],
    pub peer: Option<[u8; 32]>,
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
    #[serde(rename = "side")]
    pub role: Role,
    pub folder_id: [u8; 16],
    pub private_key: [u8; 32],
    // A joined device has only this pairing, with the creator.
    #[serde(flatten)]
    primary: Pairing,
    #[serde(default)]
    additional: Vec<Pairing>,
    pub membership: Option<Membership>,
    #[serde(rename = "group_generation")]
    pub generation: Option<[u8; 16]>,
    /// The address a joined device tries before the ones it discovers.
    pub address: Option<SocketAddrV4>,
}

impl Config {
    pub fn identity(&self) -> [u8; 32] {
        curve25519_dalek::montgomery::MontgomeryPoint::mul_base_clamped(self.private_key).to_bytes()
    }

    pub fn enroll(&self, identity: &[u8; 32]) -> Result<Membership> {
        ensure!(
            self.role == Role::Creator,
            "only the invitation creator can enroll a device"
        );
        let signing = SigningKey::from_bytes(&identity::key(
            &self.private_key,
            b"group membership signing",
        ));
        Ok(Membership {
            authority: signing.verifying_key(),
            discovery_key: identity::key(&self.private_key, b"group discovery secret"),
            certificate: signing.sign(identity),
        })
    }

    pub fn pairings(&self) -> impl Iterator<Item = &Pairing> {
        std::iter::once(&self.primary).chain(&self.additional)
    }

    pub fn pairing_mut(&mut self, slot: usize) -> &mut Pairing {
        match slot.checked_sub(1) {
            None => &mut self.primary,
            Some(slot) => &mut self.additional[slot],
        }
    }

    pub fn paired_with(&self, peer: &[u8; 32]) -> bool {
        self.pairings().any(|pair| pair.peer.as_ref() == Some(peer))
    }

    fn pending(&self) -> Option<&Pairing> {
        self.pairings().find(|pair| pair.peer.is_none())
    }
}

/// What the app shows about a configured device.
#[derive(Clone, Debug, PartialEq)]
pub struct Profile {
    pub folder: PathBuf,
    pub role: Role,
    /// The creator's unused invitation.
    pub invitation: Option<String>,
    pub peers: usize,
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
        Ok(Some(Self {
            invitation: config
                .pending()
                .filter(|_| config.role == Role::Creator)
                .map(|pair| display_code(&pair.secret)),
            peers: config.pairings().filter(|pair| pair.peer.is_some()).count(),
            folder: config.root,
            role: config.role,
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

impl Store {
    /// Configures the first device of a group and returns its pairing code.
    pub fn invite(&self, folder: &Path) -> Result<String> {
        let secret = rand::random();
        self.configure(folder, Role::Creator, secret)?;
        Ok(display_code(&secret))
    }

    pub fn join(&self, folder: &Path, code: &str) -> Result<()> {
        self.configure(folder, Role::Joined, parse_code(code)?)
    }

    /// Returns the unused pairing code, or a new one once it was used.
    pub fn add_device(&self) -> Result<String> {
        let mut config = self.config()?;
        ensure!(
            config.role == Role::Creator,
            "create invitations on the device that created the group"
        );
        if let Some(pair) = config.pending() {
            return Ok(display_code(&pair.secret));
        }
        let secret = rand::random();
        config.additional.push(Pairing { secret, peer: None });
        self.save_config(&config)?;
        Ok(display_code(&secret))
    }

    pub fn set_address(&self, address: Option<SocketAddrV4>) -> Result<()> {
        let mut config = self.config()?;
        config.address = address;
        self.save_config(&config)
    }

    fn configure(&self, root: &Path, role: Role, secret: [u8; 16]) -> Result<()> {
        ensure!(
            !self.dir.join("config.json").try_exists()?,
            "this state directory is already configured"
        );
        fs::create_dir_all(root)?;
        let root = root.canonicalize()?;
        ensure!(
            !self.dir.starts_with(&root) && !root.starts_with(&self.dir),
            "choose separate, non-overlapping state and sync directories"
        );
        self.save_config(&Config {
            private_key: identity::generate_private_key()?,
            folder_id: Tree::register(&root)?,
            root,
            role,
            primary: Pairing { secret, peer: None },
            additional: Vec::new(),
            membership: None,
            generation: None,
            address: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_from_version_0_6_still_open() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (state, folder) = (dir.path().join("state"), dir.path().join("sync"));
        let store = Store::open(&state)?;
        let code = store.invite(&folder)?;
        // Before 0.7 the optional fields were left out, and each pairing had a generation.
        let path = state.join("config.json");
        let mut config: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
        let fields = config.as_object_mut().unwrap();
        for name in ["additional", "membership", "group_generation", "address"] {
            fields.remove(name).unwrap();
        }
        fields.insert(
            "folder_generation".into(),
            serde_json::json!([7u8; 16].to_vec()),
        );
        fs::write(&path, config.to_string())?;
        assert_eq!(
            Profile::read(&state)?.unwrap(),
            Profile {
                folder: folder.canonicalize()?,
                role: Role::Creator,
                invitation: Some(code.clone()),
                peers: 0,
                address: None,
            }
        );
        assert_eq!(store.add_device()?, code);
        Ok(())
    }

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
