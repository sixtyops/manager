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
pub mod mcp;
pub mod memory_probe;
mod outbound_http;
pub mod queue;
#[path = "devices/read_contract/mod.rs"]
pub mod read_contract;
pub mod recovery;
mod secrets;
pub mod snapshots;
#[path = "devices/read_contract/ssh.rs"]
pub(crate) mod ssh;
mod stop;
mod system_backup;
#[path = "devices/tachyon/read.rs"]
pub mod tachyon;
#[path = "devices/read_contract/transport.rs"]
pub(crate) mod transport;
mod weather;
pub(crate) use tachyon as tachyon_reader;

pub use bootstrap::{StartupError, serve};
pub use config::ConfigError;

#[path = "devices/cambium/read.rs"]
pub mod cambium;
pub mod devices;
#[path = "devices/mikrotik/mod.rs"]
pub(crate) mod mikrotik;
#[path = "devices/ubiquiti/read.rs"]
pub mod ubiquiti;
