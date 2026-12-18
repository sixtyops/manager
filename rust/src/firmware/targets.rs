use super::{
    Admin, Error, Store,
    sources::{self, SourceFamily},
};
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

#[derive(Serialize)]
pub(super) struct Catalog {
    #[serde(flatten)]
    pub family: &'static SourceFamily,
    releases: Vec<Image>,
    #[serde(skip)]
    pin: Option<String>,
    #[serde(skip)]
    pub downgrade: bool,
    pub min_days_between_updates: i64,
    #[serde(skip)]
    pub security_override: bool,
}

impl Catalog {
    pub fn target(&self) -> Option<&Image> {
        match &self.pin {
            None => self.latest(),
            Some(sha) => self
                .releases
                .iter()
                .find(|r| r.downloaded && &r.sha256 == sha),
        }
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
        value["target"] = json!(self.target().map(|image| json!({
            "version":image.version,
            "sha256":image.sha256,
            "security_override":self.security_override,
            "pinned":self.pin.is_some(),"downgrade_confirmed":self.downgrade
        })));
        value
    }
}

fn key(family: &SourceFamily) -> String {
    format!("firmware.target.{}.{}", family.vendor, family.family)
}

pub(super) async fn catalog(
    conn: &mut SqliteConnection,
    family: &'static SourceFamily,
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
    let (pin, downgrade, min_days_between_updates, security_override) = sqlx::query_as(
        "SELECT pin,allow_downgrade,min_days_between_updates,security_override
         FROM firmware_family_targets WHERE vendor=? AND family=?",
    )
    .bind(family.vendor)
    .bind(family.family)
    .fetch_optional(conn)
    .await?
    .unwrap_or_default();
    Ok(Catalog {
        family,
        releases,
        pin,
        downgrade,
        min_days_between_updates,
        security_override,
    })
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
    for family in sources::target_families() {
        let running = running_versions(&mut tx, family).await?;
        let mut view = catalog(&mut tx, family).await?.view(&running);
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
    Json(input): Json<Pin>,
) -> Result<Json<Value>, Error> {
    let family = sources::target_families()
        .find(|f| f.vendor == input.vendor && f.family == input.family)
        .ok_or(Error::Missing)?;
    let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await?;
    let current = catalog(&mut tx, family).await?;
    let days = input
        .min_days_between_updates
        .map_or(current.min_days_between_updates, i64::from);
    if days > 365 {
        return Err(Error::Conflict("Set cadence between 0 and 365 days."));
    }
    let (pin, downgrade, security) = match input.version {
        VersionChange::Keep if !input.allow_downgrade => {
            if input.security_override.is_some() {
                if current.pin.is_none() || current.pin != input.expected_sha256 {
                    return Err(Error::Conflict("The pin changed. Refresh the targets."));
                }
            } else if input.min_days_between_updates.is_none() {
                return Err(Error::Conflict("Choose a version or cadence."));
            }
            (
                current.pin.as_deref(),
                current.downgrade,
                input.security_override.unwrap_or(current.security_override),
            )
        }
        VersionChange::Follow if input.security_override != Some(true) => (None, false, false),
        VersionChange::Pin(version) => {
            let image = current
                .releases
                .iter()
                .find(|r| r.downloaded && r.version == version)
                .ok_or(Error::Missing)?;
            let running = running_versions(&mut tx, family).await?;
            let downgrade = current.downgrade_possible(&version, &running);
            if downgrade
                && !input.allow_downgrade
                && !current.has_online_upgrade(&version, &running)
            {
                return Err(Error::Downgrade);
            }
            if input.expected_sha256.is_some_and(|sha| sha != image.sha256) {
                return Err(Error::Conflict("The image changed. Refresh the targets."));
            }
            (
                Some(image.sha256.as_str()),
                downgrade && input.allow_downgrade,
                input.security_override.unwrap_or_default(),
            )
        }
        _ => return Err(Error::Conflict("Choose a version to pin.")),
    };
    sqlx::query(
        "INSERT INTO firmware_family_targets
         (vendor,family,pin,allow_downgrade,min_days_between_updates,security_override)
         VALUES(?,?,?,?,?,?) ON CONFLICT(vendor,family) DO UPDATE SET
         pin=excluded.pin,allow_downgrade=excluded.allow_downgrade,
         min_days_between_updates=excluded.min_days_between_updates,
         security_override=excluded.security_override",
    )
    .bind(family.vendor)
    .bind(family.family)
    .bind(pin)
    .bind(downgrade)
    .bind(days)
    .bind(security)
    .execute(&mut *tx)
    .await?;
    let updated = catalog(&mut tx, family).await?;
    sqlx::query(
        "INSERT INTO audit_events(actor,request_id,action,target,detail_json)
         VALUES(?,?,'firmware.target',?,?)",
    )
    .bind(admin.username())
    .bind(admin.request_id())
    .bind(key(family))
    .bind(
        json!({"pin":updated.pin,"allow_downgrade":updated.downgrade,
        "min_days_between_updates":days,"security_override":security})
        .to_string(),
    )
    .execute(&mut *tx)
    .await?;
    let running = running_versions(&mut tx, family).await?;
    tx.commit().await?;
    Ok(Json(updated.view(&running)))
}
