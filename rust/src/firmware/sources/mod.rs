use super::catalog_types::{Empty, Release, SourceFamily};
use super::{Admin, Error, MAX_IMAGE, Publication, Store, hex_digest, publish, staging};
use axum::{Extension, Json, extract::State};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::AsyncWriteExt,
    sync::{RwLock, RwLockReadGuard, watch},
};
use transport::binary_name;
mod cambium;
mod mirror;
mod pending;
mod tachyon;
pub(crate) mod transport;
mod wave;

const SYNC_STALE_SECONDS: i64 = 36 * 60 * 60;

struct ScheduledSync<'a> {
    gate: &'a RwLock<()>,
    restore_id: i64,
}

impl<'g> ScheduledSync<'g> {
    async fn permit<'a>(&'a self, store: &Store) -> Result<RwLockReadGuard<'a, ()>, Error> {
        let permit = self.gate.read().await;
        let restore_id: i64 =
            sqlx::query_scalar("SELECT COALESCE(max(id), 0) FROM recovery_restores")
                .fetch_one(&store.database)
                .await?;
        if restore_id != self.restore_id {
            return Err(Error::Busy);
        }
        Ok(permit)
    }

    async fn capture(gate: &'g RwLock<()>, store: &Store) -> Result<Self, Error> {
        let _permit = gate.read().await;
        let restore_id: i64 =
            sqlx::query_scalar("SELECT COALESCE(max(id), 0) FROM recovery_restores")
                .fetch_one(&store.database)
                .await?;
        Ok(Self { gate, restore_id })
    }
}

async fn local_permit<'a>(
    scheduled: Option<&'a ScheduledSync<'_>>,
    store: &Store,
) -> Result<Option<RwLockReadGuard<'a, ()>>, Error> {
    match scheduled {
        Some(sync) => sync.permit(store).await.map(Some),
        None => Ok(None),
    }
}

impl SourceFamily {
    pub(super) fn matches_model(&self, model: &str) -> bool {
        self.models().contains(&model)
            || (self.vendor == "cambium"
                && crate::devices::registry::find_model(self.vendor, model)
                    .is_some_and(|spec| spec.family == self.family))
    }

    pub(super) fn version_key(&self, version: &str) -> Option<[u32; 5]> {
        if self.vendor == "ubiquiti" {
            return wave::version_key(version.strip_prefix('v').unwrap_or(version));
        }
        if self.vendor == "cambium" {
            use super::protocol::version::Channel;
            let ([major, minor, patch], channel, build) =
                super::policy::version(self.vendor, version)?;
            let (stage, revision) = match channel {
                Channel::Beta(n) => (0, n.unwrap_or_default()),
                Channel::Rc(n) => (1, n.unwrap_or_default()),
                Channel::Stable => (2, build.unwrap_or_default()),
            };
            return Some([major, minor, patch, stage, revision]);
        }
        let [major, minor, patch, build] = super::policy::components(version)?;
        Some([major, minor, patch, build, 0])
    }
}

trait FirmwareSource: Sync {
    fn families(&self) -> &'static [SourceFamily];
    fn pages(&self) -> &'static str;
    fn binaries(&self) -> &'static str;
    fn parse(&self, family: &'static SourceFamily, html: &str) -> Result<Vec<Release>, Error>;
}

pub(crate) struct Feed(&'static dyn FirmwareSource);

impl Feed {
    pub(crate) const TACHYON_FEED: Self = Self(&tachyon::Tachyon);
    pub(crate) const WAVE_FEED: Self = Self(&wave::Wave);
    pub(crate) const CAMBIUM_FEED: Self = Self(&cambium::Cambium);
}

#[derive(Clone, Copy)]
pub(crate) struct Feeds(&'static [Feed]);

impl Feeds {
    pub(crate) const fn new(feeds: &'static [Feed]) -> Self {
        Self(feeds)
    }

    fn sources(self) -> impl Iterator<Item = &'static dyn FirmwareSource> {
        self.0.iter().map(|feed| feed.0)
    }

    pub(super) fn registered(self) -> impl Iterator<Item = &'static SourceFamily> {
        self.sources().flat_map(FirmwareSource::families)
    }

    pub(super) fn contains(self, family: &SourceFamily) -> bool {
        self.registered()
            .any(|f| f.vendor == family.vendor && f.family == family.family)
    }

    // Keep local pins and cadence checks available when a feed is disabled.
    pub(super) fn families(self) -> impl Iterator<Item = &'static SourceFamily> {
        self.registered()
            .chain(reserved_families().filter(move |family| !self.contains(family)))
    }
}

// Mirrors must never take over a built-in identity, even when its feed is disabled.
fn reserved_families() -> impl Iterator<Item = &'static SourceFamily> {
    Feeds::new(&[Feed::TACHYON_FEED, Feed::WAVE_FEED, Feed::CAMBIUM_FEED]).registered()
}

impl Release {
    // Cambium publishes no checksum. Pin the first download to its local SHA-256.
    fn checksum_or_digest<'a>(&'a self, digest: &'a str) -> &'a str {
        if self.vendor == "cambium" && self.checksum.is_empty() {
            digest
        } else {
            &self.checksum
        }
    }

    async fn discover(&self, store: &Store) -> Result<(), Error> {
        sqlx::query(
            "INSERT INTO firmware_releases(vendor,family,version,channel,checksum)
                     VALUES(?,?,?,?,?) ON CONFLICT(vendor,family,version) DO NOTHING",
        )
        .bind(&self.vendor)
        .bind(&self.family)
        .bind(&self.version)
        .bind(self.channel)
        .bind(&self.checksum)
        .execute(&store.database)
        .await?;
        Ok(())
    }

    pub(super) async fn record(
        &self,
        conn: &mut sqlx::SqliteConnection,
        admin: Option<&Admin>,
        id: i64,
        digest: &str,
    ) -> Result<(), Error> {
        let changed = sqlx::query(
            "INSERT INTO firmware_releases(vendor,family,version,channel,checksum,sha256)
            VALUES(?,?,?,?,?,?) ON CONFLICT(vendor,family,version) DO UPDATE SET
            channel=excluded.channel, sha256=excluded.sha256, checksum=excluded.checksum
            WHERE sha256 IS NULL OR (sha256=excluded.sha256 AND checksum=excluded.checksum)",
        )
        .bind(&self.vendor)
        .bind(&self.family)
        .bind(&self.version)
        .bind(self.channel)
        .bind(self.checksum_or_digest(digest))
        .bind(digest)
        .execute(&mut *conn)
        .await?;
        if changed.rows_affected() != 1 {
            return Err(Error::Vendor);
        }
        if let Some(admin) = admin {
            admin.record(conn, "firmware.fetched", id).await?;
        } else {
            sqlx::query(
                "INSERT INTO audit_events(request_id,action,target) VALUES(?,'firmware.fetched',?)",
            )
            .bind(crate::auth::request_id()?)
            .bind(id.to_string())
            .execute(conn)
            .await?;
        }
        Ok(())
    }

    /// `requested` downloads an operator-pinned release that the catalog only lists.
    async fn download(
        &self,
        store: &Store,
        source: &dyn FirmwareSource,
        admin: Option<&Admin>,
        scheduled: Option<&ScheduledSync<'_>>,
        requested: bool,
    ) -> Result<bool, Error> {
        let filename = binary_name(source, &self.url)?;
        if !self.auto_download && !requested {
            let _permit = local_permit(scheduled, store).await?;
            self.discover(store).await?;
            return Ok(false);
        }
        let (new, cached) = self.cache_status(store, filename, scheduled).await?;
        if cached {
            return Ok(false);
        }
        {
            let _permit = local_permit(scheduled, store).await?;
            self.discover(store).await?;
        }
        let response = transport::image(source, &self.url).await?;
        self.install(store, admin, filename, response, scheduled)
            .await?;
        Ok(new)
    }

    async fn cache_status(
        &self,
        store: &Store,
        filename: &str,
        scheduled: Option<&ScheduledSync<'_>>,
    ) -> Result<(bool, bool), Error> {
        let _permit = local_permit(scheduled, store).await?;
        let existing: Option<(String, String, String, i64, String)> = sqlx::query_as(
            "SELECT checksum, channel, sha256, size, filename
                 FROM firmware_releases JOIN firmware_artifacts USING(sha256)
                 WHERE vendor=? AND family=? AND version=?",
        )
        .bind(&self.vendor)
        .bind(&self.family)
        .bind(&self.version)
        .fetch_optional(&store.database)
        .await?;
        let new = existing.is_none();
        let cached = if let Some((checksum, channel, sha, size, name)) = existing {
            if checksum != self.checksum_or_digest(&sha) || filename != name {
                return Err(Error::Vendor);
            }
            channel == self.channel && super::check_blob(store, &sha, size).await?
        } else {
            false
        };
        Ok((new, cached))
    }

    async fn install(
        &self,
        store: &Store,
        admin: Option<&Admin>,
        filename: &str,
        mut response: reqwest::Response,
        scheduled: Option<&ScheduledSync<'_>>,
    ) -> Result<(), Error> {
        let advertised = response.content_length();
        let (mut file, path) = staging(&store.directory).await?;
        let mut sha = Sha256::new();
        let mut md5 = md5::Md5::new();
        let mut size = 0;
        while let Some(chunk) = response.chunk().await.map_err(|_| Error::Vendor)? {
            if chunk.len() > MAX_IMAGE - size {
                return Err(Error::TooLarge);
            }
            size += chunk.len();
            sha.update(&chunk);
            md5.update(&chunk);
            file.write_all(&chunk).await?;
        }
        let digest = hex_digest(sha);
        let expected = self.checksum_or_digest(&digest);
        let actual = if expected.len() == 64 {
            &digest
        } else {
            &hex_digest(md5)
        };
        if size == 0 || advertised.is_some_and(|n| n != size as u64) || actual != expected {
            return Err(Error::Vendor);
        }
        file.flush().await?;
        file.sync_all().await?;
        drop(file);
        let _gate = local_permit(scheduled, store).await?;
        let _io = store.io_permit.try_acquire().map_err(|_| Error::Busy)?;
        if let Err(error) = publish(
            store,
            Publication::Fetch(self, admin),
            path,
            filename,
            &digest,
            i64::try_from(size).map_err(|_| Error::TooLarge)?,
        )
        .await
        {
            if store.reclaim(Some(&digest)).await.is_err() {
                tracing::error!("firmware.cleanup_failed");
            }
            return Err(error);
        }
        Ok(())
    }
}

async fn sync(
    store: &Store,
    admin: Option<&Admin>,
    scheduled: Option<&ScheduledSync<'_>>,
) -> Result<Value, Error> {
    if store.feeds.0.is_empty() {
        return Err(Error::Conflict("Firmware feeds are disabled."));
    }
    let _permit = store.fetch_permit.try_acquire().map_err(|_| Error::Busy)?;
    let mut count = 0;
    let mut failed = false;
    for source in store.feeds.sources() {
        let mut articles = std::collections::HashSet::new();
        for family in source.families() {
            if !articles.insert(family.article()) {
                continue;
            }
            let releases = match transport::page(source, family).await {
                Ok(html) => {
                    tokio::task::spawn_blocking(move || source.parse(family, &html)).await?
                }
                Err(error) => Err(error),
            };
            let Ok(releases) = releases else {
                tracing::warn!(article = family.article(), "firmware.discovery_failed");
                failed = true;
                continue;
            };
            for release in releases {
                match release
                    .download(store, source, admin, scheduled, false)
                    .await
                {
                    Ok(new) => count += usize::from(new),
                    Err(error) => {
                        tracing::warn!(family = release.family, %error, "firmware.download_failed");
                        failed = true;
                    }
                }
            }
        }
    }
    match mirror::sync(store, admin, scheduled).await {
        Ok(new) => count += new,
        Err(error) => {
            tracing::warn!(%error, "firmware.mirror_sync_failed");
            failed = true;
        }
    }
    if failed {
        return Err(Error::Vendor);
    }
    let checked = jiff::Timestamp::now().as_second();
    {
        let _permit = local_permit(scheduled, store).await?;
        record_sync_success(store, checked).await?;
    }
    Ok(json!({"checked_at":checked,"new_releases":count}))
}

async fn record_sync_success(store: &Store, checked: i64) -> Result<(), Error> {
    let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query(
        "INSERT INTO settings VALUES('firmware.last_checked_at',?)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
    )
    .bind(checked.to_string())
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM settings WHERE key IN ('firmware.sync_failure_started_at','firmware.sync_stale_alerted_at')")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

async fn scheduled_sync_failed(
    store: &Store,
    error: &Error,
    scheduled: Option<&ScheduledSync<'_>>,
) -> Result<(), Error> {
    tracing::error!(name: "firmware.sync_failed", %error, "firmware.sync_failed");
    let _permit = local_permit(scheduled, store).await?;
    let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query(
        "INSERT INTO audit_events(request_id,action,target,detail_json) VALUES(?,'firmware.sync_failed','scheduled',?)",
    )
    .bind(crate::auth::request_id()?)
    .bind(json!({"error":error.to_string()}).to_string())
    .execute(&mut *tx)
    .await?;

    let now = jiff::Timestamp::now().as_second();
    let last_success: Option<String> =
        sqlx::query_scalar("SELECT value FROM settings WHERE key='firmware.last_checked_at'")
            .fetch_optional(&mut *tx)
            .await?;
    if last_success.is_none() {
        sqlx::query(
            "INSERT INTO settings(key,value) VALUES('firmware.sync_failure_started_at',?) ON CONFLICT(key) DO NOTHING",
        )
        .bind(now.to_string())
        .execute(&mut *tx)
        .await?;
    }
    let baseline = match &last_success {
        Some(value) => value.parse::<i64>().unwrap_or(now),
        None => sqlx::query_scalar::<_, String>(
            "SELECT value FROM settings WHERE key='firmware.sync_failure_started_at'",
        )
        .fetch_one(&mut *tx)
        .await?
        .parse::<i64>()
        .unwrap_or(now),
    };
    if now.saturating_sub(baseline) < SYNC_STALE_SECONDS {
        tx.commit().await?;
        return Ok(());
    }
    let last_alert: Option<String> =
        sqlx::query_scalar("SELECT value FROM settings WHERE key='firmware.sync_stale_alerted_at'")
            .fetch_optional(&mut *tx)
            .await?;
    if last_alert
        .and_then(|value| value.parse::<i64>().ok())
        .is_some_and(|at| now.saturating_sub(at) < SYNC_STALE_SECONDS)
    {
        tx.commit().await?;
        return Ok(());
    }
    tracing::error!(name: "firmware.sync_stale", hours = now.saturating_sub(baseline) / 3600, "firmware.sync_stale");
    sqlx::query(
        "INSERT INTO audit_events(request_id,action,target,detail_json) VALUES(?,'firmware.sync_stale','scheduled',?)",
    )
    .bind(crate::auth::request_id()?)
    .bind(json!({"last_success_at":last_success,"stale_after_seconds":SYNC_STALE_SECONDS}).to_string())
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO settings(key,value) VALUES('firmware.sync_stale_alerted_at',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
    )
    .bind(now.to_string())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub(super) async fn fetch(
    State(store): State<Store>,
    Extension(admin): Extension<Admin>,
    Json(_): Json<Empty>,
) -> Result<Json<Value>, Error> {
    sync(&store, Some(&admin), None).await.map(Json)
}

impl Store {
    pub(crate) async fn sync_releases(
        &self,
        gate: Arc<RwLock<()>>,
        mut stop: watch::Receiver<bool>,
    ) {
        if self.feeds.0.is_empty() {
            return;
        }
        let mut interval = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(60),
            Duration::from_hours(24),
        );
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Durable pending pins resume after a restart. Busy work retries on this tick.
        let mut pending = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(5),
            Duration::from_secs(60),
        );
        pending.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        while !*stop.borrow() {
            let full = tokio::select! {
                biased;
                _ = stop.changed() => break,
                _ = interval.tick() => true,
                _ = pending.tick() => false,
                () = self.pending_wake.notified() => false,
            };
            let work = async {
                let scheduled = match ScheduledSync::capture(&gate, self).await {
                    Ok(scheduled) => scheduled,
                    Err(error) => {
                        tracing::error!(%error, "firmware.sync_failure_audit_failed");
                        return;
                    }
                };
                if !full {
                    if let Err(error) = pending::run(self, &scheduled).await {
                        tracing::warn!(%error, "firmware.pending_deferred");
                    }
                } else if let Err(error) = sync(self, None, Some(&scheduled)).await
                    && let Err(audit_error) =
                        scheduled_sync_failed(self, &error, Some(&scheduled)).await
                {
                    tracing::error!(%audit_error, "firmware.sync_failure_audit_failed");
                }
            };
            tokio::select! {
                biased;
                _ = stop.changed() => break,
                () = work => {}
            }
        }
    }
}

#[cfg(test)]
mod tests;
