use super::*;

fn settings(zip: Option<&str>) -> Settings {
    Settings {
        enabled: true,
        zip: zip.map(str::to_owned),
        min_c: Some(DEFAULT_MIN_C),
    }
}

fn at(ms: i64) -> Timestamp {
    Timestamp::from_millisecond(ms).unwrap()
}

#[test]
fn classifies_temperature_and_observation_age() {
    let now = at(3_000_000);
    for (temp_c, age, expected) in [
        (-4.0, 0, StateName::Ok),
        (-4.01, 0, StateName::Cold),
        (20.0, MAX_AGE_MS, StateName::Ok),
        (20.0, MAX_AGE_MS + 1, StateName::Stale),
        (20.0, -1, StateName::Stale),
    ] {
        let sample = Sample {
            temp_c,
            sampled_at: at(now.as_millisecond() - age),
        };
        let status = settings(Some("00501")).status(Some(sample), now);
        assert_eq!(status.status, expected);
        assert_eq!(status.hold_reason().is_some(), expected != StateName::Ok);
    }
}

#[test]
fn disabled_allows_without_zip_or_observation() {
    let status = Settings::default().status(None, at(0));
    assert_eq!(status.status, StateName::Disabled);
    assert!(status.hold_reason().is_none());
}

#[test]
fn enabled_holds_for_invalid_zip_or_missing_observation() {
    for zip in [
        None,
        Some("1234"),
        Some("01234-5678"),
        Some("12/34"),
        Some("１２３４５"),
    ] {
        let status = settings(zip).status(None, at(0));
        assert_eq!(status.status, StateName::Stale);
        assert!(status.detail.contains("ZIP"));
    }
    let status = settings(Some("00501")).status(None, at(0));
    assert_eq!(status.status, StateName::Stale);
    assert_eq!(status.detail, UNAVAILABLE);
}

#[tokio::test]
async fn cached_observation_cannot_authorize_a_different_zip() -> Result<(), sqlx::Error> {
    let db = SqlitePool::connect("sqlite::memory:").await?;
    let mut conn = db.acquire().await?;
    sqlx::query("CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT)")
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "INSERT INTO settings VALUES ('weather_check_enabled','true'), ('zip_code','00501')",
    )
    .execute(&mut *conn)
    .await?;
    let guard = Guard::default();
    *guard.0.entry.write().await = Some(Entry {
        zip: "00501".to_owned(),
        checked: Instant::now(),
        sample: Some(Sample {
            temp_c: 0.0,
            sampled_at: Timestamp::now(),
        }),
    });
    assert_eq!(guard.cached(&mut conn).await?.status, StateName::Ok);
    sqlx::query("UPDATE settings SET value='10001' WHERE key='zip_code'")
        .execute(&mut *conn)
        .await?;
    let status = guard.cached(&mut conn).await?;
    assert_eq!(status.status, StateName::Stale);
    assert!(status.temp_c.is_none());
    Ok(())
}

#[tokio::test]
async fn failed_refresh_invalidates_a_warm_sample() -> Result<(), sqlx::Error> {
    let db = SqlitePool::connect("sqlite::memory:").await?;
    let mut conn = db.acquire().await?;
    sqlx::raw_sql(
        "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT);
         INSERT INTO settings VALUES ('weather_check_enabled','true'), ('zip_code','00501');",
    )
    .execute(&mut *conn)
    .await?;
    let guard = Guard::default();
    guard
        .refresh_zip("00501", async {
            Ok(Sample {
                temp_c: 20.0,
                sampled_at: Timestamp::now(),
            })
        })
        .await;
    assert!(guard.cached(&mut conn).await?.hold_reason().is_none());
    if let Some(entry) = guard.0.entry.write().await.as_mut() {
        entry.checked -= FRESHNESS;
    }
    guard
        .refresh_zip("00501", async { Err(provider::Error::Unavailable) })
        .await;
    let status = guard.cached(&mut conn).await?;
    assert_eq!(status.hold_reason(), Some(UNAVAILABLE));
    assert!(status.temp_c.is_none());
    Ok(())
}
