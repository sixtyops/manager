use std::collections::BTreeMap;

use axum::{Extension, Json, extract::State};
use jiff::Timestamp;
use serde_json::{Value, json};

use super::schedule;
use crate::firmware::{Admin, Error, Store};

const DAY_MS: i64 = 86_400_000;

fn windows(settings: &BTreeMap<String, String>, now: i64) -> Vec<[i64; 2]> {
    let mut cursor = now;
    let mut result = Vec::new();
    // Automatic plans start at ordinal one. The UI applies the draft ramp to each full window.
    while cursor < now + 366 * DAY_MS {
        let Ok(window) = schedule::resolve_from_settings(settings, cursor, None) else {
            break;
        };
        if window.window_end_utc_ms <= cursor {
            break;
        }
        result.push([window.start_utc_ms, window.cutoff_utc_ms]);
        cursor = window.window_end_utc_ms;
    }
    result
}

pub(in crate::firmware) async fn read(
    State(store): State<Store>,
    Extension(_): Extension<Admin>,
) -> Result<Json<Value>, Error> {
    let now = Timestamp::now().as_millisecond();
    let mut tx = store.database.begin().await?;
    let settings: BTreeMap<String, String> = sqlx::query_as(
        "SELECT key, value FROM settings WHERE key IN
         ('schedule_enabled','schedule_days','schedule_start_hour','schedule_end_hour',
          'timezone','firmware_window_ramp_minutes')",
    )
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .collect();
    let history: Vec<(i64, i64, i64, i64)> = sqlx::query_as(
        "WITH events(at, updates, fixes, errors) AS (
            SELECT unixepoch(updated_at), state='succeeded', 0, state='failed'
            FROM firmware_attempts WHERE state IN ('succeeded','failed')
            UNION ALL
            SELECT finished_at/1000, 0, outcome='succeeded', outcome='failed'
            FROM config_write_attempts WHERE outcome IN ('succeeded','failed')
         )
         SELECT at / 3600 * 3600, SUM(updates), SUM(fixes), SUM(errors)
         FROM events WHERE at BETWEEN ? AND ? GROUP BY 1 ORDER BY 1",
    )
    .bind((now - 733 * DAY_MS) / 1000)
    .bind(now / 1000)
    .fetch_all(&mut *tx)
    .await?;
    let seconds: Option<f64> = sqlx::query_scalar(
        "SELECT AVG(seconds) FROM (
            SELECT unixepoch(updated_at)-unixepoch(created_at) AS seconds
            FROM firmware_attempts WHERE state='succeeded' AND updated_at > created_at
            AND unixepoch(updated_at)>unixepoch(created_at)
            ORDER BY updated_at DESC LIMIT 50
        )",
    )
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    let ramp = settings
        .get("firmware_window_ramp_minutes")
        .map_or("[30,120]", String::as_str);
    Ok(Json(json!({
        "now_ms": now,
        "windows": windows(&settings, now),
        "ramp_minutes": serde_json::from_str::<Vec<u8>>(ramp).ok(),
        "seconds_per_update": seconds,
        "hourly": history,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projections_observe_local_days_clock_changes_and_reserve() {
        let mut settings = BTreeMap::from([
            ("schedule_enabled".into(), "true".into()),
            ("schedule_days".into(), "sun".into()),
            ("schedule_start_hour".into(), "1".into()),
            ("schedule_end_hour".into(), "4".into()),
            ("timezone".into(), "America/Chicago".into()),
        ]);
        let now = "2026-03-08T06:00:00Z"
            .parse::<Timestamp>()
            .unwrap()
            .as_millisecond();
        let upcoming = windows(&settings, now);
        assert_eq!(upcoming[0], [now + 3_600_000, now + 9_900_000]);
        assert_eq!(upcoming[1][0], now + 7 * DAY_MS);
        assert_eq!(upcoming[1][1] - upcoming[1][0], 165 * 60_000);
        assert_eq!(windows(&settings, upcoming[0][1])[0], upcoming[1]);
        settings.insert("schedule_enabled".into(), "false".into());
        assert_eq!(windows(&settings, now), Vec::<[i64; 2]>::new());
    }
}
