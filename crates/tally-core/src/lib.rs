#![cfg_attr(not(test), deny(unsafe_code))]
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::unreachable,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented
    )
)]

pub mod agent;
pub mod archive;
pub mod arrange;
pub mod background;
pub mod bus;
pub mod config;
pub mod defaults;
pub mod entry;
pub mod ipc;
pub mod journal;
pub mod listing;
pub mod location;
pub mod mounts;
mod named;
pub mod nearby;
pub mod needs;
pub mod operations;
pub mod order;
pub mod plugins;
pub mod process;
pub mod recent;
pub mod remote;
pub mod safe_fs;
pub mod search;
pub mod session;
pub mod state;
pub mod task;
pub mod thumbnails;
pub mod trash;
pub mod worker;
pub mod xdg;

#[cfg(test)]
#[path = "../tests/own_home/mod.rs"]
mod own_home;
#[cfg(test)]
#[path = "../tests/scripts/mod.rs"]
mod scripts;

pub use entry::Entry;
pub use location::Location;

pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
