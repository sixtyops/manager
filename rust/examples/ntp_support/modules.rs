mod admission {
    include!("../../src/admission/mod.rs");

    impl Service {
        pub(crate) fn example_queue(&self) -> Arc<Queue<ClaimWriter>> {
            self.queue.clone()
        }
    }
}
#[path = "../../src/audit/mod.rs"]
mod audit;
#[path = "../../src/auth/mod.rs"]
mod auth;
#[allow(
    unfulfilled_lint_expectations,
    reason = "The examples call the pin approval service before the release router does"
)]
mod bootstrap {
    include!("../../src/bootstrap/mod.rs");

    pub(crate) use inventory::Inventory;

    pub(crate) fn example_inventory_router(inventory: Inventory) -> Router {
        inventory::router(inventory)
    }
}
#[path = "../../src/config/mod.rs"]
mod config;
#[path = "../../src/config_preview/mod.rs"]
mod config_preview;
#[allow(dead_code, reason = "NTP examples do not exercise the restore executor")]
#[path = "../../src/config_restore/mod.rs"]
mod config_restore;
#[path = "../../src/executor/mod.rs"]
mod executor;
#[path = "../../src/firmware/mod.rs"]
mod firmware;
#[path = "../../src/health/mod.rs"]
mod health;
#[allow(unfulfilled_lint_expectations, reason = "The examples call the poll services before a release worker does")]
#[path = "../../src/queue/mod.rs"]
pub mod queue;
#[path = "../../src/devices/read_contract/mod.rs"]
pub mod read_contract;
#[path = "../../src/recovery/mod.rs"]
pub mod recovery;
#[path = "../../src/secrets/mod.rs"]
mod secrets;
#[path = "../../src/snapshots/mod.rs"]
pub mod snapshots;
#[path = "../../src/stop/mod.rs"]
mod stop;
#[path = "../../src/system_backup/mod.rs"]
mod system_backup;
#[path = "../../src/devices/tachyon/read.rs"]
pub mod tachyon_reader;
pub use bootstrap::{StartupError, serve};
pub use config::ConfigError;

#[cfg(test)]
#[path = "../../src/devices/cambium/read.rs"]
mod cambium;

#[path = "session.rs"]
mod session;
