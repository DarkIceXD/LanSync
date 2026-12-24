//! The sync engine shared by the command line and the app.
mod control;
mod discovery;
mod files;
mod identity;
mod model;
mod network;
mod profile;
mod store;
mod sync;
mod wire;

pub use control::{Control, Event};
pub use network::{Options, run};
pub use profile::{Profile, Role, default_state, parse_address};
pub use store::Store;
