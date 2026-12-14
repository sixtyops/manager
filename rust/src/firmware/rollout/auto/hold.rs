use crate::firmware::{Error, targets::Catalog};
use jiff::Timestamp;
use sqlx::SqliteConnection;
use std::collections::HashSet;

pub(super) const BLOCKED_REASON: &str = "Firmware Hold is active for this family.";

const DEFAULT_HOLD_DAYS: i64 = 6;
const MIN_HOLD_DAYS: i64 = 6;
const MAX_HOLD_DAYS: i64 = 365;
const DAY_MILLIS: i64 = 86_400_000;

pub(super) async fn held_families(
    conn: &mut SqliteConnection,
    catalogs: &[Catalog],
    now_ms: i64,
) -> Result<HashSet<String>, Error> {
    let raw_days: Option<String> =
        sqlx::query_scalar("SELECT value FROM settings WHERE key='firmware_canary_hold_days'")
            .fetch_optional(&mut *conn)
            .await?;
    let days = hold_days(raw_days.as_deref());

    let mut held = HashSet::new();
    for catalog in catalogs {
        let Some(image) = catalog.target() else {
            continue;
        };
        if let Some(days) = days
            && (hold_elapsed(&image.filename, days, now_ms)
                || proven_on_target(conn, catalog, image).await?)
        {
            continue;
        }
        held.insert(catalog.family.family.to_owned());
    }
    Ok(held)
}

fn hold_days(raw: Option<&str>) -> Option<i64> {
    match raw {
        None => Some(DEFAULT_HOLD_DAYS),
        Some(value) => value
            .parse::<i64>()
            .ok()
            .filter(|days| (MIN_HOLD_DAYS..=MAX_HOLD_DAYS).contains(days)),
    }
}

async fn proven_on_target(
    conn: &mut SqliteConnection,
    catalog: &Catalog,
    image: &crate::firmware::targets::Image,
) -> Result<bool, Error> {
    let models: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT d.model
         FROM firmware_attempts a
         JOIN devices d ON d.id=a.device_id
         JOIN inventory_device_state actual ON actual.id=d.id
         WHERE d.role IN ('ap','switch')
           AND lower(d.vendor)=lower(?) AND d.model=a.model
           AND length(trim(coalesce(d.verified_serial,'')))>0
           AND length(coalesce(d.pinned_fingerprint,X''))=32
           AND a.state='succeeded' AND a.outcome='verified'
           AND a.artifact_sha256=? AND a.target_version=?
           AND d.firmware_version=a.target_version
           AND coalesce(d.last_error,'')=''
           AND d.last_seen_at=d.observed_at
           AND d.observed_at<=unixepoch()
           AND actual.status='online'
           AND a.id=(SELECT max(latest.id) FROM firmware_attempts latest WHERE latest.device_id=a.device_id)",
    )
    .bind(catalog.family.vendor)
    .bind(&image.sha256)
    .bind(&image.version)
    .fetch_all(&mut *conn)
    .await?;
    Ok(models
        .into_iter()
        .any(|model| catalog.family.models.contains(&model.as_str())))
}

fn hold_elapsed(filename: &str, days: i64, now_ms: i64) -> bool {
    release_at_ms(filename)
        .and_then(|release_ms| release_ms.checked_add(days.checked_mul(DAY_MILLIS)?))
        .is_some_and(|clears_at| now_ms >= clears_at)
}

fn release_at_ms(filename: &str) -> Option<i64> {
    let (_, suffix) = filename.split_once("-r")?;
    let (build, rest) = suffix.split_once('-')?;
    let (date, tail) = rest.split_once('-')?;
    if build.is_empty()
        || !build.bytes().all(|b| b.is_ascii_digit())
        || date.len() != 8
        || !date.bytes().all(|b| b.is_ascii_digit())
        || tail.contains("-r")
    {
        return None;
    }
    let year = &date[..4];
    let month = &date[4..6];
    let day = &date[6..8];
    let timestamp = format!("{year}-{month}-{day}T00:00:00Z");
    Some(timestamp.parse::<Timestamp>().ok()?.as_millisecond())
}

#[cfg(test)]
mod tests {
    use super::{DAY_MILLIS, hold_days, hold_elapsed, release_at_ms};

    #[test]
    fn release_date_hold_clears_at_exact_boundary() {
        let released = release_at_ms("tna-30x-1.15.1-r55177-20250101-image.bin").unwrap();
        let clears_at = released + 6 * DAY_MILLIS;
        assert!(!hold_elapsed(
            "tna-30x-1.15.1-r55177-20250101-image.bin",
            6,
            clears_at - 1
        ));
        assert!(hold_elapsed(
            "tna-30x-1.15.1-r55177-20250101-image.bin",
            6,
            clears_at
        ));
        assert!(hold_elapsed(
            "tna-30x-1.15.1-r55177-20250101-image.bin",
            6,
            clears_at + 1
        ));
    }

    #[test]
    fn missing_and_invalid_release_dates_never_clear_by_time() {
        for filename in [
            "tna-30x-1.15.1-r55177-image.bin",
            "tna-30x-1.15.1-r55177-20250230-image.bin",
            "tna-30x-1.15.1-r55177-2025011-image.bin",
            "tna-30x-20250101-r55177-image.bin",
        ] {
            assert!(release_at_ms(filename).is_none());
            assert!(!hold_elapsed(filename, 6, i64::MAX));
        }
    }

    #[test]
    fn hold_days_uses_the_default_and_rejects_invalid_values() {
        assert_eq!(hold_days(None), Some(6));
        assert_eq!(hold_days(Some("6")), Some(6));
        assert_eq!(hold_days(Some("365")), Some(365));
        for value in ["", "0", "5", "366", "six", "6.0"] {
            assert_eq!(hold_days(Some(value)), None);
        }
    }
}
