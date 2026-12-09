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
