//! Public CLI profile and event stream. No private profile data or peer protocol types.
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum ProfileRole {
    #[serde(rename = "Host")]
    Creator,
    #[serde(rename = "Guest")]
    Joined,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Profile {
    pub folder: PathBuf,
    pub role: ProfileRole,
    pub invitation: Option<String>,
    pub paired: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_count: Option<usize>,
}

pub const EVENT_VERSION: u8 = 1;

#[derive(Debug, Serialize, Deserialize)]
pub struct Report {
    pub version: u8,
    #[serde(flatten)]
    pub event: Event,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Listening {
        port: u16,
    },
    PeerPinned {
        device: String,
    },
    RoundCompleted {
        conflicts: usize,
    },
    RetryScheduled {
        address: String,
        reason: String,
    },
    SessionEnded {
        reason: String,
    },
    Conflict {
        path: String,
        reason: String,
    },
    Received {
        path: String,
    },
    Removed {
        path: String,
    },
    #[serde(other)]
    Unknown,
}

impl std::fmt::Display for Event {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Listening { port } => write!(f, "Listening on TCP port {port}."),
            Self::PeerPinned { device } => write!(f, "Paired with device {device}."),
            Self::RoundCompleted { conflicts } => write!(f, "Sync complete. Conflicts {conflicts}"),
            Self::RetryScheduled { address, reason } => write!(f, "Will retry {address}: {reason}"),
            Self::SessionEnded { reason } => write!(f, "Session ended: {reason}"),
            Self::Conflict { path, reason } => write!(f, "Conflict at {path:?}: {reason}."),
            Self::Received { path } => write!(f, "Received {path:?}."),
            Self::Removed { path } => write!(f, "Removed {path:?}."),
            Self::Unknown => Ok(()),
        }
    }
}
