//! Claim one scheduled job in an isolated acceptance workspace.

use std::{
    io,
    num::NonZeroUsize,
    path::PathBuf,
    time::{Duration, Instant},
};

use jiff::{Timestamp, civil::Weekday, tz::TimeZone};
use serde::Deserialize;
use serde_json::{Value, json};
use sixtyops_manager::queue::{
    ClaimWriter, ClockReading, LeaseRequest, Queue, ScheduledClaim,
    windows::{ScheduleZone, WindowSettings},
};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

#[derive(Deserialize)]
struct Input {
    database: PathBuf,
    site_id: String,
    job_id: i64,
    now: String,
    expires_at: String,
    enabled: bool,
    timezone: String,
    weekdays: Vec<i8>,
    start_hour: i8,
    end_hour: i8,
    ramp_minutes: Vec<u8>,
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let output = match serde_json::from_reader::<_, Input>(io::stdin().lock()) {
        Ok(input) => match run(input).await {
            Ok(result) => result,
            Err(error) => json!({"error": error.to_string()}),
        },
        Err(_) => json!({"error": "invalid_acceptance_queue_claim_clock_input"}),
    };
    println!("{output}");
}

async fn run(input: Input) -> Result<Value, Box<dyn std::error::Error>> {
    let now = ClockReading {
        utc_ms: input.now.parse::<Timestamp>()?.as_millisecond(),
        monotonic: Instant::now(),
    };
    let request = LeaseRequest::new(
        "acceptance",
        now,
        input.expires_at.parse::<Timestamp>()?.as_millisecond(),
    )?;
    let days = input
        .weekdays
        .into_iter()
        .map(Weekday::from_monday_zero_offset)
        .collect::<Result<Vec<_>, _>>()?;
    let settings = WindowSettings {
        enabled: input.enabled,
        zone: ScheduleZone::Named(TimeZone::get(&input.timezone)?),
        days: &days,
        start_hour: input.start_hour,
        end_hour: input.end_hour,
        ramp_minutes: &input.ramp_minutes,
        ordinal: NonZeroUsize::MIN,
        stored_cutoff: None,
    };

    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(input.database)
                .busy_timeout(Duration::from_secs(5)),
        )
        .await?;
    let queue = Queue::new(pool, ClaimWriter, || now).await?;
    let claim = queue
        .claim_scheduled(&input.site_id, input.job_id, &request, || now, &settings)
        .await?;
    Ok(match claim {
        ScheduledClaim::Ready { lease, window } => json!({
            "state": "claimed",
            "job_id": lease.job_id(),
            "generation": lease.generation(),
            "cutoff_utc_ms": window.cutoff_utc_ms,
        }),
        ScheduledClaim::Recover(lease) => json!({
            "state": "recovery_required",
            "job_id": lease.job_id(),
            "generation": lease.generation(),
        }),
        ScheduledClaim::Disabled => json!({"state": "disabled"}),
        ScheduledClaim::Deferred { next_start_utc_ms } => json!({
            "state": "deferred",
            "next_start_utc_ms": next_start_utc_ms,
        }),
        ScheduledClaim::Unavailable => json!({"state": "unavailable"}),
    })
}
