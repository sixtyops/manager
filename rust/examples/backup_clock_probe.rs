//! Serve Manager with an acceptance clock for backup timestamps.

use std::{
    path::Path,
    process::ExitCode,
    sync::atomic::{AtomicI64, Ordering},
};

use jiff::Timestamp;
use sixtyops_manager::snapshots::serve_with_backup_clock;

fn read_clock(path: &Path) -> Option<i64> {
    Some(
        std::fs::read_to_string(path)
            .ok()?
            .trim()
            .parse::<Timestamp>()
            .ok()?
            .as_millisecond(),
    )
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt().with_ansi(false).init();
    let Some(path) = std::env::var_os("ACCEPTANCE_CLOCK_FILE").map(std::path::PathBuf::from) else {
        eprintln!("invalid_acceptance_backup_clock_input");
        return ExitCode::FAILURE;
    };
    let Some(initial) = read_clock(&path) else {
        eprintln!("invalid_acceptance_backup_clock_input");
        return ExitCode::FAILURE;
    };
    let last = AtomicI64::new(initial);
    let clock = move || {
        if let Some(now) = read_clock(&path) {
            last.store(now, Ordering::Relaxed);
            now
        } else {
            tracing::error!("invalid_acceptance_backup_clock_input");
            last.load(Ordering::Relaxed)
        }
    };
    match serve_with_backup_clock(clock).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(%error, "manager.failed");
            ExitCode::FAILURE
        }
    }
}
