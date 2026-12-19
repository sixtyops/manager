mod admission {
    include!("../../src/admission/mod.rs");

    impl Service {
        pub(crate) fn example_queue(&self) -> Arc<Queue<ClaimWriter>> {
            self.queue.clone()
        }
    }
}
#[path = "../../src/arming/mod.rs"]
mod arming;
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
    pub(crate) fn example_write_gate(
        app: Router,
        gate: std::sync::Arc<tokio::sync::RwLock<()>>,
    ) -> Router {
        app.layer(axum::middleware::from_fn_with_state(gate, write_gate::admit))
    }
}
#[path = "../../src/config/mod.rs"]
mod config;
#[path = "../../src/config_preview/mod.rs"]
mod config_preview;
#[path = "../../src/config_jobs/mod.rs"]
mod config_jobs;
#[path = "../../src/executor/mod.rs"]
mod executor;
#[path = "../../src/firmware/mod.rs"]
mod firmware;
#[path = "../../src/health/mod.rs"]
mod health;
#[path = "../../src/outbound_http.rs"]
mod outbound_http;
#[allow(unfulfilled_lint_expectations, reason = "The examples call the poll services before a release worker does")]
#[path = "../../src/queue/mod.rs"]
pub mod queue;
#[path = "../../src/devices/read_contract/mod.rs"]
pub mod read_contract;
#[path = "../../src/devices/read_contract/ssh.rs"]
pub(crate) mod ssh;
#[path = "../../src/devices/read_contract/transport.rs"]
pub(crate) mod transport;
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
#[path = "../../src/weather/mod.rs"]
mod weather;
#[path = "../../src/devices/tachyon/read.rs"]
pub mod tachyon_reader;
pub use bootstrap::{StartupError, serve};
pub use config::ConfigError;

# [path = "../../src/devices/cambium/read.rs"]
pub mod cambium;
#[path = "../../src/devices/mikrotik/mod.rs"]
pub(crate) mod mikrotik;
#[path = "../../src/devices/ubiquiti/read.rs"]
pub mod ubiquiti;
#[path = "../../src/devices/mod.rs"]
pub mod devices;

#[path = "session.rs"]
mod session;

#[cfg(feature = "bench")]
// The NTP examples include polling without bench.rs.
const _: () = {
    let _ = bootstrap::polling::bench_poll_ap_once;
    let _ = ssh::Login::Key;
    let _ = mikrotik::hex_baseline;
};
