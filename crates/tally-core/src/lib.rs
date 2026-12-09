pub mod agent;
pub mod archive;
pub mod config;
pub mod entry;
pub mod ipc;
pub mod listing;
pub mod location;
pub mod mounts;
pub mod operations;
pub mod process;
pub mod recent;
pub mod remote;
pub mod safe_fs;
pub mod search;
pub mod state;
pub mod thumbnails;
pub mod trash;
pub mod worker;
pub mod xdg;

pub use entry::Entry;
pub use location::Location;

pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
