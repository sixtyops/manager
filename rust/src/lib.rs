//! Manager startup and HTTP service.

mod auth;
mod bootstrap;
mod config;
mod health;

pub use bootstrap::{StartupError, serve};
pub use config::ConfigError;
