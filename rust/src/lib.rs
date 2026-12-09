//! Manager startup and HTTP service.

mod audit;
mod auth;
mod bootstrap;
mod config;
mod health;
mod polling;
pub mod queue;
#[path = "devices/read_contract/mod.rs"]
mod read_contract;
pub mod recovery;
mod secrets;
mod system_backup;
#[path = "devices/tachyon/read.rs"]
mod tachyon;

pub use bootstrap::{StartupError, serve};
pub use config::ConfigError;
