//! The sync engine shared by the command line and the app.
mod control;
mod discovery;
mod files;
mod group;
mod identity;
mod model;
mod network;
mod profile;
mod progress;
mod store;
mod sync;
mod wire;

pub use control::{Control, Event};
pub use network::{Options, run};
pub use profile::{Device, Profile, default_state, host_name, parse_address};
pub use progress::Progress;
pub use store::Store;
