use std::{collections::BTreeMap, num::NonZeroUsize};

use jiff::{civil::Weekday, tz::TimeZone};
use sqlx::SqliteConnection;

use crate::queue::{
    QueueError,
    windows::{Decision, ScheduleZone, WindowError, WindowSettings},
};

pub(super) async fn admission(
    conn: &mut SqliteConnection,
    job_id: i64,
    now_ms: i64,
) -> Result<Decision, QueueError> {
    let ordinal: Option<i64> = sqlx::query_scalar(
        "SELECT claim_window_ordinal FROM config_job_admission WHERE job_id = ?",
    )
    .bind(job_id)
    .fetch_optional(&mut *conn)
    .await?
    .flatten();
    let ordinal = ordinal
        .and_then(|value| usize::try_from(value).ok())
        .and_then(NonZeroUsize::new)
        .ok_or(QueueError::TransitionRejected)?;

    let settings: BTreeMap<String, String> = sqlx::query_as(
        "SELECT key, value FROM settings WHERE key IN (
             'schedule_enabled', 'schedule_days', 'schedule_start_hour', 'schedule_end_hour',
             'timezone', 'firmware_window_ramp_minutes'
         )",
    )
    .fetch_all(conn)
    .await?
    .into_iter()
    .collect();
    let get = |key| settings.get(key).map(String::as_str);
    if get("schedule_enabled") != Some("true") {
        return Ok(Decision::Disabled);
    }
    let days = get("schedule_days")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|day| !day.is_empty())
        .map(weekday)
        .collect::<Result<Vec<_>, _>>()?;
    if days.is_empty() {
        return Ok(Decision::Disabled);
    }
    let zone = TimeZone::get(get("timezone").ok_or(WindowError::InvalidSettings)?)
        .map_err(|_| WindowError::InvalidSettings)?;
    let hour = |key| {
        get(key)
            .and_then(|value| value.parse().ok())
            .ok_or(WindowError::InvalidSettings)
    };
    let ramp =
        serde_json::from_str::<Vec<u8>>(get("firmware_window_ramp_minutes").unwrap_or("[30,120]"))
            .map_err(|_| WindowError::InvalidSettings)?;
    Ok(WindowSettings {
        enabled: true,
        zone: ScheduleZone::Named(zone),
        days: &days,
        start_hour: hour("schedule_start_hour")?,
        end_hour: hour("schedule_end_hour")?,
        ramp_minutes: &ramp,
        ordinal,
        stored_cutoff: None,
    }
    .admission(now_ms)?)
}

fn weekday(day: &str) -> Result<Weekday, WindowError> {
    match day {
        "mon" => Ok(Weekday::Monday),
        "tue" => Ok(Weekday::Tuesday),
        "wed" => Ok(Weekday::Wednesday),
        "thu" => Ok(Weekday::Thursday),
        "fri" => Ok(Weekday::Friday),
        "sat" => Ok(Weekday::Saturday),
        "sun" => Ok(Weekday::Sunday),
        _ => Err(WindowError::InvalidSettings),
    }
}
