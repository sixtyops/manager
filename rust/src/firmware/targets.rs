use super::{Admin, Error, Store, catalog_types::SourceFamily, sources::Feeds};
use axum::{Extension, Json, extract::State};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::SqliteConnection;

#[derive(sqlx::FromRow)]
struct RunningVersion {
    model: String,
    version: String,
    online: bool,
}

#[derive(sqlx::FromRow, Serialize)]
pub(super) struct Image {
    pub version: String,
    pub sha256: String,
    channel: String,
    downloaded: bool,
    #[serde(skip)]
    pub filename: String,
    #[serde(skip)]
    pub size: i64,
}

/// A pinned release whose image is not verified yet.
#[derive(Clone)]
struct Pending {
    version: String,
    checksum: String,
    state: &'static str,
    error: Option<String>,
}

const DOWNLOADING: &str = "downloading";
const VERIFY_FAILED: &str = "verify_failed";

#[derive(Serialize)]
pub(super) struct Catalog {
    #[serde(flatten)]
    pub family: &'static SourceFamily,
    releases: Vec<Image>,
    #[serde(skip)]
    pin: Option<String>,
    #[serde(skip)]
    feed_registered: bool,
    #[serde(skip)]
    pub downgrade: bool,
    pub min_days_between_updates: i64,
    #[serde(skip)]
    pub security_override: bool,
    #[serde(skip)]
    pending: Option<Pending>,
    #[serde(skip)]
    generation: i64,
}

impl Catalog {
    // SAFETY INVARIANT: a pending or failed pin has no target. It never falls back to stable.
    pub fn target(&self) -> Option<&Image> {
        if self.pending.is_some() {
            return None;
        }
        match &self.pin {
            None if self.feed_registered => self.latest(),
            None => None,
            Some(sha) => self
                .releases
                .iter()
                .find(|r| r.downloaded && &r.sha256 == sha),
        }
    }
    pub fn unverified_reason(&self) -> Option<&'static str> {
        self.pending
            .as_ref()
            .map(|pending| {
                if pending.state == VERIFY_FAILED {
                    "The pinned image failed verification. Retry the download."
                } else {
                    "The pinned image is downloading. Wait for verification."
                }
            })
            .or_else(|| {
                (!self.feed_registered && self.pin.is_none())
                    .then_some("Firmware feed is disabled. Pin a local image.")
            })
    }

    fn latest(&self) -> Option<&Image> {
        self.releases
            .iter()
            .find(|r| r.downloaded && r.channel == "stable")
    }
    fn downgrade_possible(&self, version: &str, running: &[RunningVersion]) -> bool {
        let older = |other: &str| self.family.version_key(version) < self.family.version_key(other);
        self.latest().is_some_and(|r| older(&r.version))
            || self.target().is_some_and(|r| older(&r.version))
            || running
                .iter()
                .any(|radio| self.family.matches_model(&radio.model) && older(&radio.version))
    }

    fn has_online_upgrade(&self, version: &str, running: &[RunningVersion]) -> bool {
        let Some(target) = self.family.version_key(version) else {
            return false;
        };
        running.iter().any(|radio| {
            radio.online
                && self.family.matches_model(&radio.model)
                && self
                    .family
                    .version_key(&radio.version)
                    .is_some_and(|current| current < target)
        })
    }

    fn view(&self, running: &[RunningVersion]) -> Value {
        let mut value = json!(self);
        if self.family.vendor == "cambium" {
            let models = crate::devices::registry::models_for_vendor(self.family.vendor)
                .filter(|spec| spec.family == self.family.family)
                .map(|spec| spec.model)
                .collect::<Vec<_>>();
            value["models"] = json!(models);
        }
        for (index, image) in self.releases.iter().enumerate() {
            value["releases"][index]["requires_downgrade"] = json!(
                self.downgrade_possible(&image.version, running)
                    && !self.has_online_upgrade(&image.version, running)
            );
        }
        value["latest_stable"] = json!(self.latest());
        value["target"] = match &self.pending {
            Some(pending) => json!({
                "version":pending.version,"sha256":null,"security_override":false,
                "pinned":true,"downgrade_confirmed":self.downgrade,
                "verification_state":pending.state,"verification_error":pending.error
            }),
            None => json!(self.target().map(|image| json!({
                "version":image.version,
                "sha256":image.sha256,
                "security_override":self.security_override,
                "pinned":self.pin.is_some(),"downgrade_confirmed":self.downgrade,
                "verification_state":"verified"
            }))),
        };
        value
    }
}

const UNVERIFIED_OVERRIDE: &str = "Set the security override after the image is verified.";

fn key(family: &SourceFamily) -> String {
    format!("firmware.target.{}.{}", family.vendor, family.family)
}

pub(super) async fn catalog(
    conn: &mut SqliteConnection,
    family: &'static SourceFamily,
    feeds: Feeds,
) -> Result<Catalog, Error> {
    let mut releases = sqlx::query_as::<_, Image>(
        "SELECT version,coalesce(sha256,'') AS sha256,channel,
            size IS NOT NULL AS downloaded,coalesce(filename,'') AS filename,coalesce(size,0) AS size
         FROM firmware_releases LEFT JOIN firmware_artifacts USING(sha256)
         WHERE vendor=? AND family=?",
    )
    .bind(family.vendor)
    .bind(family.family)
    .fetch_all(&mut *conn)
    .await?;
    if family.vendor == "cambium"
        && let Some(spec) = crate::devices::registry::models_for_vendor(family.vendor)
            .find(|spec| spec.family == family.family)
    {
        let uploaded = sqlx::query_as::<_, Image>(
            "SELECT p.target_version AS version,p.sha256,'uploaded' AS channel,
                1 AS downloaded,a.filename,a.size
             FROM firmware_approvals p JOIN firmware_artifacts a USING(sha256)
             WHERE p.vendor=? AND p.model=?
             GROUP BY p.target_version
             HAVING count(DISTINCT p.sha256)=1",
        )
        .bind(family.vendor)
        .bind(spec.model)
        .fetch_all(&mut *conn)
        .await?;
        for image in uploaded {
            match releases.iter_mut().find(|r| r.version == image.version) {
                Some(row) if !row.downloaded => *row = image,
                None => releases.push(image),
                Some(_) => {}
            }
        }
    }
    releases.sort_by_key(|image| std::cmp::Reverse(family.version_key(&image.version)));
    let row: TargetRow = sqlx::query_as(
        "SELECT pin,allow_downgrade,min_days_between_updates,security_override,
            pending_version,pending_checksum,pending_state,pending_error,pending_generation
         FROM firmware_family_targets WHERE vendor=? AND family=?",
    )
    .bind(family.vendor)
    .bind(family.family)
    .fetch_optional(conn)
    .await?
    .unwrap_or_default();
    let pending = row.pending_version.map(|version| Pending {
        version,
        checksum: row.pending_checksum.unwrap_or_default(),
        state: if row.pending_state.as_deref() == Some(DOWNLOADING) {
            DOWNLOADING
        } else {
            VERIFY_FAILED
        },
        error: row.pending_error,
    });
    Ok(Catalog {
        family,
        releases,
        pin: row.pin,
        feed_registered: feeds.contains(family),
        downgrade: row.allow_downgrade,
        min_days_between_updates: row.min_days_between_updates,
        security_override: row.security_override,
        pending,
        generation: row.pending_generation,
    })
}

#[derive(Default, sqlx::FromRow)]
struct TargetRow {
    pin: Option<String>,
    allow_downgrade: bool,
    min_days_between_updates: i64,
    security_override: bool,
    pending_version: Option<String>,
    pending_checksum: Option<String>,
    pending_state: Option<String>,
    pending_error: Option<String>,
    pending_generation: i64,
}

async fn running_versions(
    conn: &mut SqliteConnection,
    family: &SourceFamily,
) -> Result<Vec<RunningVersion>, Error> {
    Ok(sqlx::query_as(
        "SELECT d.model,d.firmware_version AS version,
                coalesce(state.status='online',0) AS online
         FROM devices d JOIN inventory_device_state state ON state.id=d.id
         WHERE d.vendor=? COLLATE NOCASE AND d.firmware_version IS NOT NULL",
    )
    .bind(family.vendor)
    .fetch_all(conn)
    .await?)
}

pub(super) async fn releases(
    State(store): State<Store>,
    Extension(_): Extension<Admin>,
) -> Result<Json<Value>, Error> {
    let mut tx = store.database.begin().await?;
    let mut families = Vec::new();
    let radios: Vec<(String, String)> = sqlx::query_as("SELECT vendor,model FROM devices")
        .fetch_all(&mut *tx)
        .await?;
    for family in store.feeds.families() {
        let mut catalog = catalog(&mut tx, family, store.feeds).await?;
        if !store.feeds.contains(family) {
            catalog.releases.retain(|r| r.downloaded);
            if catalog.releases.is_empty() && catalog.pin.is_none() && catalog.pending.is_none() {
                continue;
            }
        }
        let running = running_versions(&mut tx, family).await?;
        let mut view = catalog.view(&running);
        view["device_count"] = json!(
            radios
                .iter()
                .filter(|(vendor, model)| vendor.eq_ignore_ascii_case(family.vendor)
                    && family.matches_model(model))
                .count()
        );
        families.push(view);
    }
    let checked: Option<i64> = sqlx::query_scalar(
        "SELECT CAST(value AS INTEGER) FROM settings WHERE key='firmware.last_checked_at'",
    )
    .fetch_optional(&mut *tx)
    .await?;
    Ok(Json(json!({"families":families,"last_checked_at":checked})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Pin {
    vendor: String,
    family: String,
    #[serde(default)]
    version: VersionChange,
    min_days_between_updates: Option<u16>,
    security_override: Option<bool>,
    expected_sha256: Option<String>,
    #[serde(default)]
    allow_downgrade: bool,
}

#[derive(Default, Deserialize)]
#[serde(from = "Option<String>")]
enum VersionChange {
    #[default]
    Keep,
    Follow,
    Pin(String),
}

impl From<Option<String>> for VersionChange {
    fn from(version: Option<String>) -> Self {
        version.map_or(Self::Follow, Self::Pin)
    }
}

pub(super) async fn pin(
    State(store): State<Store>,
    Extension(admin): Extension<Admin>,
    Json(mut input): Json<Pin>,
) -> Result<Json<Value>, Error> {
    let family = store
        .feeds
        .families()
        .find(|f| f.vendor == input.vendor && f.family == input.family)
        .ok_or(Error::Missing)?;
    let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await?;
    let current = catalog(&mut tx, family, store.feeds).await?;
    let days = input
        .min_days_between_updates
        .map_or(current.min_days_between_updates, i64::from);
    if days > 365 {
        return Err(Error::Conflict("Set cadence between 0 and 365 days."));
    }
    let row = match std::mem::take(&mut input.version) {
        VersionChange::Keep if !input.allow_downgrade => {
            if input.security_override.is_some() {
                if current.pending.is_some() {
                    return Err(Error::Conflict(UNVERIFIED_OVERRIDE));
                }
                if current.pin.is_none() || current.pin != input.expected_sha256 {
                    return Err(Error::Conflict("The pin changed. Refresh the targets."));
                }
            } else if input.min_days_between_updates.is_none() {
                return Err(Error::Conflict("Choose a version or cadence."));
            }
            TargetWrite {
                pin: current.pin.clone(),
                downgrade: current.downgrade,
                security: input.security_override.unwrap_or(current.security_override),
                pending: current.pending.clone(),
                generation: current.generation,
            }
        }
        VersionChange::Follow if input.security_override != Some(true) => TargetWrite {
            pin: None,
            downgrade: false,
            security: false,
            pending: None,
            generation: current.generation + 1,
        },
        VersionChange::Pin(version) => pin_version(&mut tx, &current, &input, version).await?,
        _ => return Err(Error::Conflict("Choose a version to pin.")),
    };
    if row.pending.is_some()
        && row.generation != current.generation
        && !store.feeds.contains(family)
    {
        return Err(Error::Conflict("Firmware feeds are disabled."));
    }
    write(&mut tx, family, days, &row).await?;
    let security = row.security;
    let updated = catalog(&mut tx, family, store.feeds).await?;
    sqlx::query(
        "INSERT INTO audit_events(actor,request_id,action,target,detail_json)
         VALUES(?,?,'firmware.target',?,?)",
    )
    .bind(admin.username())
    .bind(admin.request_id())
    .bind(key(family))
    .bind(
        json!({"pin":updated.pin,"allow_downgrade":updated.downgrade,
        "pending_version":updated.pending.as_ref().map(|p| &p.version),
        "min_days_between_updates":days,"security_override":security})
        .to_string(),
    )
    .execute(&mut *tx)
    .await?;
    let running = running_versions(&mut tx, family).await?;
    tx.commit().await?;
    if updated
        .pending
        .as_ref()
        .is_some_and(|p| p.state == DOWNLOADING)
    {
        store.pending_wake.notify_one();
    }
    Ok(Json(updated.view(&running)))
}

struct TargetWrite {
    pin: Option<String>,
    downgrade: bool,
    security: bool,
    pending: Option<Pending>,
    generation: i64,
}

/// Pin one release. A stored image binds at once. A discovered release waits for verification.
async fn pin_version(
    tx: &mut SqliteConnection,
    current: &Catalog,
    input: &Pin,
    version: String,
) -> Result<TargetWrite, Error> {
    let family = current.family;
    let image = current
        .releases
        .iter()
        .find(|r| r.version == version)
        .ok_or(Error::Missing)?;
    let running = running_versions(&mut *tx, family).await?;
    let downgrade = current.downgrade_possible(&version, &running);
    if downgrade && !input.allow_downgrade && !current.has_online_upgrade(&version, &running) {
        return Err(Error::Downgrade);
    }
    if input
        .expected_sha256
        .as_ref()
        .is_some_and(|sha| *sha != image.sha256)
    {
        return Err(Error::Conflict("The image changed. Refresh the targets."));
    }
    let downgrade = downgrade && input.allow_downgrade;
    if image.downloaded {
        return Ok(TargetWrite {
            pin: Some(image.sha256.clone()),
            downgrade,
            security: input.security_override.unwrap_or_default(),
            pending: None,
            generation: current.generation + 1,
        });
    }
    if input.security_override == Some(true) {
        return Err(Error::Conflict(UNVERIFIED_OVERRIDE));
    }
    // A repeated pin keeps the active download. A retry or a new version starts over.
    if let Some(active) = current
        .pending
        .as_ref()
        .filter(|p| p.version == version && p.state == DOWNLOADING)
    {
        return Ok(TargetWrite {
            pin: None,
            downgrade,
            security: false,
            pending: Some(active.clone()),
            generation: current.generation,
        });
    }
    let checksum: String = sqlx::query_scalar(
        "SELECT checksum FROM firmware_releases WHERE vendor=? AND family=? AND version=?",
    )
    .bind(family.vendor)
    .bind(family.family)
    .bind(&version)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Error::Missing)?;
    Ok(TargetWrite {
        pin: None,
        downgrade,
        security: false,
        pending: Some(Pending {
            version,
            checksum,
            state: DOWNLOADING,
            error: None,
        }),
        generation: current.generation + 1,
    })
}

async fn write(
    tx: &mut SqliteConnection,
    family: &SourceFamily,
    days: i64,
    row: &TargetWrite,
) -> Result<(), Error> {
    let pending = row.pending.as_ref();
    sqlx::query(
        "INSERT INTO firmware_family_targets
         (vendor,family,pin,allow_downgrade,min_days_between_updates,security_override,
          pending_version,pending_checksum,pending_state,pending_error,pending_generation)
         VALUES(?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(vendor,family) DO UPDATE SET
         pin=excluded.pin,allow_downgrade=excluded.allow_downgrade,
         min_days_between_updates=excluded.min_days_between_updates,
         security_override=excluded.security_override,pending_version=excluded.pending_version,
         pending_checksum=excluded.pending_checksum,pending_state=excluded.pending_state,
         pending_error=excluded.pending_error,pending_generation=excluded.pending_generation",
    )
    .bind(family.vendor)
    .bind(family.family)
    .bind(&row.pin)
    .bind(row.downgrade)
    .bind(days)
    .bind(row.security)
    .bind(pending.map(|p| &p.version))
    .bind(pending.map(|p| &p.checksum))
    .bind(pending.map(|p| p.state))
    .bind(pending.and_then(|p| p.error.as_ref()))
    .bind(row.generation)
    .execute(tx)
    .await?;
    Ok(())
}
