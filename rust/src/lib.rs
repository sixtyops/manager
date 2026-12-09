//! Manager startup and HTTP service.

mod audit;
mod auth;
mod bootstrap;
mod config;
mod health;
pub mod queue;
pub mod recovery;
mod secrets;
mod system_backup;

pub use bootstrap::{StartupError, serve};
pub use config::ConfigError;

#[cfg(test)]
#[path = "devices/read_contract/mod.rs"]
mod read_contract;

#[cfg(test)]
#[path = "devices/cambium/read.rs"]
mod cambium;
