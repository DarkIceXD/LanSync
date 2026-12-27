//! The sync engine shared by the command line and the app.
mod choice;
mod control;
mod discovery;
mod files;
mod group;
mod identity;
mod model;
mod names;
mod network;
#[cfg_attr(windows, path = "os/windows.rs")]
#[cfg_attr(not(windows), path = "os/unix.rs")]
mod os;
mod profile;
mod progress;
mod store;
mod sync;
mod wire;

pub use choice::{Choice, Keep};
pub use control::{Control, Event, Reason};
pub use network::{Options, run};
pub use os::{default_state, host_name};
pub use profile::{DEFAULT_PORT, Device, Profile, parse_address};
pub use progress::Progress;
pub use store::Store;
