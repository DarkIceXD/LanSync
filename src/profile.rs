//! Device identity, membership and user-facing profile operations.
use crate::{identity, model::Manifest, store::Store};
use anyhow::{ensure, Context, Result};
use data_encoding::BASE32_NOPAD;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use lansync_contract::{Profile, ProfileRole};
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    path::{Path, PathBuf},
};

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
    #[serde(rename = "side")]
    pub role: ProfileRole,
    pub folder_id: [u8; 16],
    pub private_key: [u8; 32],
    // Keep the original pairing and its history in their 0.2 locations.
    #[serde(flatten)]
    pub primary: Pairing,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    additional: Vec<Pairing>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub membership: Option<Membership>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_generation: Option<[u8; 16]>,
}

impl Config {
    pub fn identity(&self) -> [u8; 32] {
        curve25519_dalek::montgomery::MontgomeryPoint::mul_base_clamped(self.private_key).to_bytes()
    }

    pub fn enroll(&self, identity: &[u8; 32]) -> Result<Membership> {
        ensure!(
            self.role == ProfileRole::Creator,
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

pub fn default_state() -> Result<PathBuf> {
    if let Some(dir) = env::var_os("XDG_STATE_HOME") {
        return Ok(PathBuf::from(dir).join("lansync"));
    }
    Ok(
        PathBuf::from(env::var_os("HOME").context("set HOME or supply --state")?)
            .join(".local/state/lansync"),
    )
}

pub fn read_profile(state: &Path, invitation: bool, peer_count: bool) -> Result<Option<Profile>> {
    // Atomic config replacement permits reads while the engine holds the profile lock.
    let path = state.join("config.json");
    if !path.try_exists()? {
        return Ok(None);
    }
    let config: Config = serde_json::from_reader(fs::File::open(&path)?)
        .with_context(|| format!("the sync profile {} is damaged", path.display()))?;
    let count = config.peer_count();
    let invitation = config
        .pending()
        .filter(|_| invitation && config.role == ProfileRole::Creator)
        .map(|pair| display_code(&pair.secret));
    Ok(Some(Profile {
        folder: config.root,
        role: config.role,
        paired: count > 0,
        invitation,
        peer_count: peer_count.then_some(count),
    }))
}

impl Store {
    pub fn pin_peer(&self, config: &mut Config, slot: usize, remote: [u8; 32]) -> Result<()> {
        config.pin(slot, remote)?;
        self.save_config(config)
            .context("persisting the paired device identity")
    }
    pub fn invite_device(&self) -> Result<[u8; 16]> {
        let mut config = self.config()?;
        ensure!(
            config.role == ProfileRole::Creator,
            "create invitations on the host"
        );
        if let Some(pair) = config.pending() {
            return Ok(pair.secret);
        }
        let secret = make_code();
        config.additional.push(Pairing {
            secret,
            peer: None,
            folder_generation: None,
        });
        self.peer_history(config.additional.len())
            .checkpoint(&Manifest::new())?;
        self.save_config(&config)?;
        Ok(secret)
    }
    pub fn init(&self, root: &Path, role: ProfileRole, secret: [u8; 16]) -> Result<()> {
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
        let private_key = identity::generate_private_key()?;
        let folder_id = crate::files::Tree::register(&root)?;
        self.peer_history(0).checkpoint(&Manifest::new())?;
        self.save_config(&Config {
            root,
            role,
            primary: Pairing {
                secret,
                peer: None,
                folder_generation: None,
            },
            private_key,
            folder_id,
            additional: Vec::new(),
            membership: None,
            group_generation: None,
        })
    }
}
