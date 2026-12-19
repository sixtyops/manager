use super::Target;
use crate::firmware::Store;
use jiff::Timestamp;
use sqlx::SqliteConnection;

pub(crate) fn reason(
    last: Option<&str>,
    days: i64,
    security: bool,
    now: Timestamp,
) -> Option<String> {
    if days == 0 || security {
        return None;
    }
    let next = last?.parse::<Timestamp>().ok().and_then(|t| {
        t.checked_add(jiff::SignedDuration::from_hours(days * 24))
            .ok()
    });
    let Some(next) = next else {
        return Some("Check the last successful update time.".into());
    };
    (now < next).then(|| format!("{days}d cadence, next eligible {}", next.strftime("%F")))
}

pub(super) async fn explicit_plan(
    conn: &mut SqliteConnection,
    targets: &[Target],
    store: &Store,
) -> Result<Option<String>, sqlx::Error> {
    let now = Timestamp::now();
    for target in targets {
        let Some(family) = store
            .feeds
            .families()
            .find(|f| f.vendor == target.vendor && f.matches_model(&target.model))
        else {
            continue;
        };
        let policy = sqlx::query_as::<_, (i64, bool, Option<String>)>(
            "SELECT min_days_between_updates,security_override=1 AND pin=?,
                (SELECT max(last_success_at) FROM firmware_success_times WHERE device_id=?)
             FROM firmware_family_targets WHERE vendor=? AND family=? AND min_days_between_updates>0",
        )
        .bind(&target.sha256)
        .bind(target.device_id)
        .bind(family.vendor)
        .bind(family.family)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some((days, security, last)) = policy
            && let Some(reason) = reason(last.as_deref(), days, security, now)
        {
            return Ok(Some(format!("Device {}: {reason}", target.device_id)));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::reason;
    #[test]
    fn cadence_uses_full_days_since_success() {
        let last = Some("2026-01-01T12:00:00.500Z");
        let before = "2026-04-01T12:00:00.499Z".parse().unwrap();
        assert_eq!(
            reason(last, 90, false, before).as_deref(),
            Some("90d cadence, next eligible 2026-04-01")
        );
        for now in ["2026-04-01T12:00:00.500Z", "2026-04-02T12:00:00Z"] {
            assert_eq!(reason(last, 90, false, now.parse().unwrap()), None);
        }
        assert_eq!(reason(last, 90, true, before), None);
        assert_eq!(reason(last, 0, false, before), None);
        assert_eq!(reason(None, 90, false, before), None);
    }
}
