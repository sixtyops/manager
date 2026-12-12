//! Manager startup and HTTP service.

mod admission;
pub mod arming;
mod audit;
mod auth;
#[cfg(feature = "bench")]
pub mod bench;
pub(crate) mod bootstrap;
mod config;
mod config_jobs;
mod config_preview;
mod executor;
mod firmware;
mod health;
pub mod queue;
#[path = "devices/read_contract/mod.rs"]
pub mod read_contract;
pub mod recovery;
// Slice B8k adds the detector caller.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod rogue_dhcp;
mod secrets;
pub mod snapshots;
mod stop;
mod system_backup;
#[path = "devices/tachyon/read.rs"]
pub mod tachyon;
pub(crate) use tachyon as tachyon_reader;

pub use bootstrap::{StartupError, serve};
pub use config::ConfigError;

#[path = "devices/cambium/read.rs"]
pub mod cambium;
#[path = "devices/ubiquiti/read.rs"]
pub mod ubiquiti;
