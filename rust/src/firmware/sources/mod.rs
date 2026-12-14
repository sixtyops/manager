use super::{Admin, Error, MAX_IMAGE, Publication, Store, hex_digest, publish, staging};
use axum::{Extension, Json, extract::State};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::AsyncWriteExt,
    sync::{RwLock, watch},
};
use transport::binary_name;
mod tachyon;
mod transport;

#[derive(serde::Serialize)]
pub(super) struct SourceFamily {
    pub vendor: &'static str,
    pub family: &'static str,
    label: &'static str,
    pub models: &'static [&'static str],
    #[serde(skip)]
    article: &'static str,
}

trait FirmwareSource: Sync {
    fn families(&self) -> &'static [SourceFamily];
    fn pages(&self) -> &'static str;
    fn binaries(&self) -> &'static str;
    fn parse(&self, family: &'static SourceFamily, html: &str) -> Result<Vec<Release>, Error>;
}
static SOURCES: &[&dyn FirmwareSource] = &[&tachyon::Tachyon];

pub(super) fn families() -> impl Iterator<Item = &'static SourceFamily> {
    SOURCES.iter().flat_map(|s| s.families())
}

pub(super) struct Release {
    family: &'static SourceFamily,
    version: String,
    url: String,
    channel: &'static str,
    checksum: String,
}

impl Release {
    async fn discover(&self, store: &Store) -> Result<(), Error> {
        sqlx::query(
            "INSERT INTO firmware_releases(vendor,family,version,channel,checksum)
                     VALUES(?,?,?,?,?) ON CONFLICT(vendor,family,version) DO NOTHING",
        )
        .bind(self.family.vendor)
        .bind(self.family.family)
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
        .bind(self.family.vendor)
        .bind(self.family.family)
        .bind(&self.version)
        .bind(self.channel)
        .bind(&self.checksum)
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

    async fn download(
        &self,
        store: &Store,
        source: &dyn FirmwareSource,
        admin: Option<&Admin>,
    ) -> Result<bool, Error> {
        let filename = binary_name(source, &self.url)?;
        let existing: Option<(String, String, String, i64, String)> = sqlx::query_as(
            "SELECT checksum, channel, sha256, size, filename
             FROM firmware_releases JOIN firmware_artifacts USING(sha256)
             WHERE vendor=? AND family=? AND version=?",
        )
        .bind(self.family.vendor)
        .bind(self.family.family)
        .bind(&self.version)
        .fetch_optional(&store.database)
        .await?;
        let new = existing.is_none();
        if let Some((checksum, channel, sha, size, name)) = existing {
            if checksum != self.checksum || filename != name {
                return Err(Error::Vendor);
            }
            if channel == self.channel && super::check_blob(store, &sha, size).await? {
                return Ok(false);
            }
        }
        self.discover(store).await?;
        let response = transport::image(source, &self.url).await?;
        self.install(store, admin, filename, response).await?;
        Ok(new)
    }

    async fn install(
        &self,
        store: &Store,
        admin: Option<&Admin>,
        filename: &str,
        mut response: reqwest::Response,
    ) -> Result<(), Error> {
        let _permit = store.io_permit.try_acquire().map_err(|_| Error::Busy)?;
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
        let expected = if self.checksum.len() == 64 {
            &digest
        } else {
            &hex_digest(md5)
        };
        if size == 0 || advertised.is_some_and(|n| n != size as u64) || expected != &self.checksum {
            return Err(Error::Vendor);
        }
        file.flush().await?;
        file.sync_all().await?;
        drop(file);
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

async fn sync(store: &Store, admin: Option<&Admin>) -> Result<Value, Error> {
    let _permit = store.fetch_permit.try_acquire().map_err(|_| Error::Busy)?;
    let mut count = 0;
    let mut failed = false;
    for &source in SOURCES {
        for family in source.families() {
            let releases = match transport::page(source, family).await {
                Ok(html) => {
                    tokio::task::spawn_blocking(move || source.parse(family, &html)).await?
                }
                Err(error) => Err(error),
            };
            let Ok(releases) = releases else {
                tracing::warn!(family = family.family, "firmware.discovery_failed");
                failed = true;
                continue;
            };
            for release in releases {
                match release.download(store, source, admin).await {
                    Ok(new) => count += usize::from(new),
                    Err(error) => {
                        tracing::warn!(family = family.family, %error, "firmware.download_failed");
                        failed = true;
                    }
                }
            }
        }
    }
    if failed {
        return Err(Error::Vendor);
    }
    let checked = jiff::Timestamp::now().as_second();
    sqlx::query(
        "INSERT INTO settings VALUES('firmware.last_checked_at',?)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value",
    )
    .bind(checked.to_string())
    .execute(&store.database)
    .await?;
    Ok(json!({"checked_at":checked,"new_releases":count}))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Empty {}

pub(super) async fn fetch(
    State(store): State<Store>,
    Extension(admin): Extension<Admin>,
    Json(_): Json<Empty>,
) -> Result<Json<Value>, Error> {
    sync(&store, Some(&admin)).await.map(Json)
}

impl Store {
    pub(crate) async fn sync_releases(
        &self,
        gate: Arc<RwLock<()>>,
        mut stop: watch::Receiver<bool>,
    ) {
        let mut interval = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(60),
            Duration::from_hours(24),
        );
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        while !*stop.borrow() {
            tokio::select! {
                biased;
                _ = stop.changed() => break,
                () = async {
                    interval.tick().await;
                    let _gate = gate.read().await;
                    if let Err(error) = sync(self, None).await {
                        tracing::warn!(%error, "firmware.sync_failed");
                    }
                } => {}
            }
        }
    }
}

#[cfg(test)]
mod tests;
