use std::{
    fs::{self, DirBuilder},
    io,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use axum::{
    Extension, Form, Json, Router,
    extract::{Multipart, Request, State, multipart::MultipartError},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use tempfile::TempPath;
use thiserror::Error;
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncWriteExt},
    sync::Semaphore,
    task::spawn_blocking,
    time::timeout,
};

use crate::{
    auth::{Admin, AuthError, InventoryActor},
    recovery::{SecretStore, StoreError, sync_directory},
};

mod activate;
mod attempt;
mod catalog;
mod dispatch;
mod eligibility;
mod framing;
pub(crate) mod leases;
mod policy;
mod reclaim;
mod rollout;
mod sources;
mod stage;
mod targets;

/// Spawn the background scheduled rollout worker when enabled.
pub(crate) use rollout::spawn as spawn_rollout_worker;

const MAX_IMAGE: usize = 500 * 1024 * 1024;
const MAX_BODY: usize = MAX_IMAGE + 4096;
const MAX_STORAGE: u64 = 4 * 1024 * 1024 * 1024;
const MAX_BLOBS: usize = 4096;
const STAGING: &str = ".upload-";
const UPLOAD_DEADLINE: Duration = Duration::from_secs(300);
const DEADLINE: Duration = Duration::from_secs(30);

#[derive(Debug, Error)]
enum Error {
    #[error("The vendor release or download failed verification.")]
    Vendor,
    #[error("{0}")]
    Conflict(&'static str),
    #[error("Confirm the older target version.")]
    Downgrade,
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error("Send one file and its SHA-256 checksum.")]
    InvalidUpload,
    #[error("Firmware exceeds the upload size limit.")]
    TooLarge,
    #[error("The file does not match the SHA-256 checksum.")]
    Checksum,
    #[error("Firmware storage is full.")]
    Full,
    #[error("Firmware storage is busy. Try again.")]
    Busy,
    #[error("Firmware I/O timed out. Try again.")]
    Timeout,
    #[error("This image is unavailable.")]
    Missing,
    #[error("The image does not match the vendor, model or version.")]
    Incompatible,
    #[error("This checksum belongs to a file with a different name.")]
    FilenameConflict,
    #[error("Cannot access firmware storage.")]
    Io(#[from] io::Error),
    #[error("Cannot access firmware records.")]
    Database(#[from] sqlx::Error),
    #[error("Cannot finish firmware file work.")]
    Task(#[from] tokio::task::JoinError),
}

impl From<MultipartError> for Error {
    fn from(error: MultipartError) -> Self {
        if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
            Self::TooLarge
        } else {
            Self::InvalidUpload
        }
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let status = match self {
            Self::Auth(error) => return error.into_response(),
            Self::InvalidUpload | Self::Checksum | Self::Incompatible => StatusCode::BAD_REQUEST,
            Self::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::Full => StatusCode::INSUFFICIENT_STORAGE,
            Self::Busy => StatusCode::TOO_MANY_REQUESTS,
            Self::Timeout => StatusCode::REQUEST_TIMEOUT,
            Self::Missing => StatusCode::NOT_FOUND,
            Self::Vendor => StatusCode::BAD_GATEWAY,
            Self::Downgrade => return (
                StatusCode::CONFLICT,
                Json(json!({"detail": self.to_string(), "code":"downgrade_requires_confirmation"})),
            )
                .into_response(),
            Self::Conflict(_) | Self::FilenameConflict => StatusCode::CONFLICT,
            Self::Io(_) | Self::Database(_) | Self::Task(_) => {
                tracing::error!(error = ?self, "firmware.storage_failed");
                StatusCode::INTERNAL_SERVER_ERROR
            }
        };
        (status, Json(json!({ "detail": self.to_string() }))).into_response()
    }
}

#[derive(Clone)]
pub(crate) struct Store {
    database: SqlitePool,
    recovery: SecretStore,
    directory: Arc<Path>,
    fetch_permit: Arc<Semaphore>,
    io_permit: Arc<Semaphore>,
    readback_permit: Arc<Semaphore>,
    pub(crate) cleanup: leases::Cleanup,
}

impl Store {
    pub(crate) async fn open(
        recovery: SecretStore,
        database_path: &Path,
    ) -> Result<Self, StoreError> {
        let mut directory = database_path.as_os_str().to_owned();
        directory.push(".firmware");
        let directory = spawn_blocking(move || prepare(Path::new(&directory))).await??;
        let store = Self {
            database: recovery.database.clone(),
            recovery,
            directory: directory.into(),
            fetch_permit: Arc::new(Semaphore::new(1)),
            cleanup: leases::Cleanup::default(),
            io_permit: Arc::new(Semaphore::new(1)),
            readback_permit: Arc::new(Semaphore::new(1)),
        };
        store.reclaim(None).await?;
        Ok(store)
    }

    async fn intact(&self, digest: &str, size: i64) -> io::Result<bool> {
        let path = self.directory.join(digest);
        let metadata = match tokio::fs::symlink_metadata(&path).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        if !metadata.is_file() || i64::try_from(metadata.len()).ok() != Some(size) {
            return Ok(false);
        }
        let mut file = File::open(path).await?.take(MAX_IMAGE as u64 + 1);
        let mut buffer = vec![0; 64 * 1024];
        let mut hash = Sha256::new();
        loop {
            let length = file.read(&mut buffer).await?;
            if length == 0 {
                return Ok(hex_digest(hash) == digest);
            }
            hash.update(&buffer[..length]);
        }
    }
}

fn hex_digest(hash: impl Digest) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    hash.finalize()
        .into_iter()
        .flat_map(|byte| [HEX[usize::from(byte >> 4)], HEX[usize::from(byte & 0xf)]])
        .map(char::from)
        .collect()
}

fn prepare(directory: &Path) -> io::Result<PathBuf> {
    match DirBuilder::new().mode(0o700).create(directory) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = directory.symlink_metadata()?;
    if !metadata.is_dir()
        || metadata.mode() & 0o7777 != 0o700
        || metadata.uid() != rustix::process::geteuid().as_raw()
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let directory = directory.canonicalize()?;
    if let Some(parent) = directory.parent() {
        fs::File::open(parent)?.sync_all()?;
    }
    fs::File::open(&directory)?.sync_all()?;
    Ok(directory)
}

#[derive(sqlx::FromRow)]
struct Artifact {
    filename: String,
    size: i64,
}

impl Artifact {
    async fn find(db: &SqlitePool, digest: &str) -> Result<Option<Self>, sqlx::Error> {
        sqlx::query_as("SELECT filename, size FROM firmware_artifacts WHERE sha256 = ?")
            .bind(digest)
            .fetch_optional(db)
            .await
    }
}

pub(crate) fn router(store: Store) -> Router {
    Router::new()
        .route("/api/firmware/fetch", post(sources::fetch))
        .route("/api/firmware/releases", get(targets::releases))
        .route("/api/firmware/targets", post(targets::pin))
        .route("/api/firmware/overview", get(rollout::overview::read))
        .route("/api/firmware/plan-preview", get(rollout::auto::preview))
        .route("/api/firmware/rollouts/auto", post(rollout::auto::create))
        .route("/api/firmware/approve", post(approve))
        .route("/api/firmware/next-window", get(rollout::next_window))
        .route("/api/firmware/eligibility", get(eligibility))
        .route("/api/firmware/attempts", post(dispatch::create_attempt))
        .route("/api/firmware/attempts/{id}", get(dispatch::get_attempt))
        .route(
            "/api/firmware/attempts/{id}/readback",
            post(dispatch::readback),
        )
        .route(
            "/api/firmware/rollouts",
            post(rollout::create_rollout).get(rollout::list_rollouts),
        )
        .route("/api/firmware/rollouts/{id}", get(rollout::get_rollout))
        .route(
            "/api/firmware/rollouts/{id}/step",
            post(rollout::step_rollout),
        )
        .route(
            "/api/firmware/rollouts/{id}/resume",
            post(rollout::resume_rollout),
        )
        .route(
            "/api/firmware/rollouts/{id}/cancel",
            post(rollout::cancel_rollout),
        )
        .with_state(store)
}

pub(crate) fn upload_router(store: Store) -> Router {
    Router::new()
        .route("/api/upload-firmware", post(upload))
        .route("/api/firmware/artifacts", get(catalog::list_artifacts))
        .with_state(store)
}

async fn upload(
    State(store): State<Store>,
    Extension(actor): Extension<InventoryActor>,
    request: Request,
) -> Result<Json<Value>, Error> {
    if !actor.can_write() {
        return Err(AuthError::Forbidden.into());
    }
    if request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .is_some_and(|length| length > MAX_BODY as u64)
    {
        return Err(Error::TooLarge);
    }
    let _permit = store.io_permit.try_acquire().map_err(|_| Error::Busy)?;
    let (framing, multipart) = framing::Framing::multipart(request).await?;
    let (staged, filename, digest, size) = timeout(
        UPLOAD_DEADLINE,
        receive(multipart, &framing, &store.directory),
    )
    .await
    .map_err(|_| Error::Timeout)??;
    // The HTTP write gate drains uploads before restore clears their markers.
    if let Err(error) = publish(
        &store,
        Publication::Upload(&actor),
        staged,
        &filename,
        &digest,
        size,
    )
    .await
    {
        if let Err(cleanup) = store.reclaim(Some(&digest)).await {
            tracing::error!(error = ?cleanup, "firmware.cleanup_failed");
        }
        return Err(error);
    }
    Ok(Json(
        json!({ "filename": filename, "size": size, "sha256": digest }),
    ))
}

enum Publication<'a> {
    Upload(&'a InventoryActor),
    Fetch(&'a sources::Release, Option<&'a Admin>),
}

async fn publish(
    store: &Store,
    publication: Publication<'_>,
    staged: TempPath,
    filename: &str,
    digest: &str,
    size: i64,
) -> Result<(), Error> {
    let path = store.directory.join(digest);
    match tokio::fs::symlink_metadata(&path).await {
        Ok(_) => {
            if !check_blob(store, digest, size).await? {
                return Err(Error::Missing);
            }
            let directory = Arc::clone(&store.directory);
            spawn_blocking(move || sync_directory(&directory)).await??;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            store.mark_upload(digest).await?;
            let directory = Arc::clone(&store.directory);
            spawn_blocking(move || install(staged, &directory, &path)).await??;
        }
        Err(error) => return Err(error.into()),
    }
    let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await?;
    let id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO firmware_artifacts (sha256, filename, size) VALUES (?, ?, ?)
         ON CONFLICT (sha256) DO NOTHING RETURNING id",
    )
    .bind(digest)
    .bind(filename)
    .bind(size)
    .fetch_optional(&mut *tx)
    .await?;
    let artifact_id = if let Some(id) = id {
        if let Publication::Upload(actor) = publication {
            actor.record(&mut tx, "firmware.upload", id).await?;
        }
        id
    } else {
        let (id, existing, bytes): (i64, String, i64) =
            sqlx::query_as("SELECT id, filename, size FROM firmware_artifacts WHERE sha256 = ?")
                .bind(digest)
                .fetch_one(&mut *tx)
                .await?;
        if existing != filename || bytes != size {
            return Err(Error::FilenameConflict);
        }
        id
    };
    if let Publication::Fetch(release, admin) = publication {
        release.record(&mut tx, admin, artifact_id, digest).await?;
    }
    sqlx::query("DELETE FROM firmware_pending_uploads WHERE sha256 = ?")
        .bind(digest)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

fn install(staged: TempPath, directory: &Path, path: &Path) -> Result<(), Error> {
    let mut remaining = MAX_STORAGE;
    for (index, entry) in fs::read_dir(directory)?.enumerate() {
        let entry = entry?;
        // The staged file already counts toward the storage limit.
        remaining = remaining
            .checked_sub(entry.metadata()?.len())
            .ok_or(Error::Full)?;
        if index >= MAX_BLOBS {
            return Err(Error::Full);
        }
    }
    staged
        .persist_noclobber(path)
        .map_err(|error| error.error)?;
    sync_directory(directory)?;
    Ok(())
}

async fn staging(dir: &Path) -> Result<(File, TempPath), Error> {
    let directory = dir.to_owned();
    let (file, path) = spawn_blocking(move || {
        tempfile::Builder::new()
            .prefix(STAGING)
            .tempfile_in(directory)
    })
    .await??
    .into_parts();
    Ok((File::from_std(file), path))
}

async fn receive(
    mut body: Multipart,
    framing: &framing::Framing,
    dir: &Path,
) -> Result<(TempPath, String, String, i64), Error> {
    let mut upload = None;
    let mut checksum = None;
    loop {
        framing.read_headers();
        let Some(mut field) = body.next_field().await? else {
            break;
        };
        framing.stream_field();
        match field.name() {
            Some("file") if upload.is_none() => {
                let filename = field
                    .file_name()
                    .filter(|name| policy::filename(name))
                    .ok_or(Error::InvalidUpload)?
                    .to_owned();
                let (mut file, path) = staging(dir).await?;
                let mut hash = Sha256::new();
                let mut size = 0;
                while let Some(bytes) = field.chunk().await? {
                    size += bytes.len();
                    if size > MAX_IMAGE {
                        return Err(Error::TooLarge);
                    }
                    file.write_all(&bytes).await?;
                    hash.update(&bytes);
                }
                if size == 0 {
                    return Err(Error::InvalidUpload);
                }
                file.flush().await?;
                file.sync_all().await?;
                let size = i64::try_from(size).map_err(|_| Error::TooLarge)?;
                upload = Some((path, filename, hex_digest(hash), size));
            }
            Some("sha256") if checksum.is_none() => {
                let mut bytes = Vec::with_capacity(64);
                while let Some(chunk) = field.chunk().await? {
                    if chunk.len() > 64 - bytes.len() {
                        return Err(Error::InvalidUpload);
                    }
                    bytes.extend_from_slice(&chunk);
                }
                checksum = String::from_utf8(bytes)
                    .ok()
                    .filter(|value| policy::digest(value));
                if checksum.is_none() {
                    return Err(Error::InvalidUpload);
                }
            }
            _ => return Err(Error::InvalidUpload),
        }
    }
    let upload = upload.ok_or(Error::InvalidUpload)?;
    match checksum {
        Some(checksum) if checksum == upload.2 => Ok(upload),
        Some(_) => Err(Error::Checksum),
        None => Err(Error::InvalidUpload),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Match {
    sha256: String,
    vendor: String,
    model: String,
    running_version: String,
    target_version: String,
    #[serde(default)]
    allow_downgrade: bool,
}

async fn check_blob(store: &Store, digest: &str, size: i64) -> Result<bool, Error> {
    Ok(timeout(DEADLINE, store.intact(digest, size))
        .await
        .map_err(|_| Error::Timeout)??)
}

async fn approve(
    State(store): State<Store>,
    Extension(admin): Extension<Admin>,
    Json(input): Json<Match>,
) -> Result<Json<Value>, Error> {
    let _permit = store.io_permit.try_acquire().map_err(|_| Error::Busy)?;
    let image = Artifact::find(&store.database, &input.sha256)
        .await?
        .ok_or(Error::Missing)?;
    let allowed = if input.allow_downgrade {
        policy::compatible_with_downgrade(&input, &image.filename, true)
    } else {
        policy::compatible(&input, &image.filename)
    };
    if !allowed {
        return Err(Error::Incompatible);
    }
    let (Some(running_version), Some(target_version)) = (
        policy::canonical_version(&input.running_version),
        policy::canonical_version(&input.target_version),
    ) else {
        return Err(Error::Incompatible);
    };
    if !check_blob(&store, &input.sha256, image.size).await? {
        return Err(Error::Missing);
    }
    let mut tx = store.database.begin_with("BEGIN IMMEDIATE").await?;
    record_approval(&mut tx, &admin, &input, &running_version, &target_version).await?;
    tx.commit().await?;
    Ok(Json(json!({ "approved": true })))
}

async fn record_approval(
    conn: &mut sqlx::SqliteConnection,
    admin: &Admin,
    input: &Match,
    running_version: &str,
    target_version: &str,
) -> Result<(), Error> {
    let approval = sqlx::query_scalar::<_, i64>(
        "INSERT INTO firmware_approvals (sha256, vendor, model, running_version, target_version)
         VALUES (?, ?, ?, ?, ?) ON CONFLICT DO NOTHING RETURNING id",
    )
    .bind(&input.sha256)
    .bind(&input.vendor)
    .bind(&input.model)
    .bind(running_version)
    .bind(target_version)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(id) = approval {
        let action = if input.allow_downgrade && policy::is_downgrade(input) {
            "firmware.approve_downgrade"
        } else {
            "firmware.approve"
        };
        admin.record(conn, action, id).await?;
    }
    Ok(())
}

async fn eligibility(
    State(store): State<Store>,
    Form(input): Form<Match>,
) -> Result<Json<Value>, Error> {
    let image: Option<Artifact> = match (
        policy::canonical_version(&input.running_version),
        policy::canonical_version(&input.target_version),
    ) {
        (Some(running_version), Some(target_version)) => {
            sqlx::query_as(
                "SELECT a.filename, a.size FROM firmware_artifacts a JOIN firmware_approvals p USING (sha256)
                 WHERE a.sha256 = ? AND p.vendor = ? AND p.model = ?
                   AND p.running_version = ? AND p.target_version = ?",
            )
            .bind(&input.sha256)
            .bind(&input.vendor)
            .bind(&input.model)
            .bind(running_version)
            .bind(target_version)
            .fetch_optional(&store.database)
            .await?
        }
        _ => None,
    };
    let eligible = match image {
        // The approval row only exists after an explicit admin approval,
        // so an approved downgrade is eligible here.
        Some(image) if policy::compatible_with_downgrade(&input, &image.filename, true) => {
            let _permit = store.io_permit.try_acquire().map_err(|_| Error::Busy)?;
            check_blob(&store, &input.sha256, image.size).await?
        }
        _ => false,
    };
    Ok(Json(json!({ "eligible": eligible })))
}

#[cfg(test)]
mod downgrade_tests {
    use axum::{
        Router, ServiceExt,
        body::Body,
        extract::Request,
        http::{StatusCode, header},
    };
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};

    use super::{Store, hex_digest, router};
    use crate::{auth::Admin, bootstrap::storage::Database, recovery::SecretStore};

    const FILENAME: &str = "tna-30x-v1.15.1-r55177-20260728-tn-110-prs-squashfs-sysupgrade.bin";

    async fn open_app(root: &std::path::Path, bytes: &[u8]) -> (Router, Store, String) {
        let db_path = root.join("data/manager.db");
        let database = Database::open(&db_path).await.unwrap();
        let recovery = SecretStore::open(
            database.pool().clone(),
            root.join("keys"),
            root.join("backups"),
        )
        .await
        .unwrap();
        let store = Store::open(recovery, &db_path).await.unwrap();
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        let sha256 = hex_digest(hasher);
        std::fs::write(store.directory.join(&sha256), bytes).unwrap();
        sqlx::query("INSERT INTO firmware_artifacts (sha256, filename, size) VALUES (?, ?, ?)")
            .bind(&sha256)
            .bind(FILENAME)
            .bind(i64::try_from(bytes.len()).unwrap())
            .execute(&store.database)
            .await
            .unwrap();
        let app = router(store.clone()).layer(axum::Extension(Admin::for_test()));
        (app, store, sha256)
    }

    pub(super) async fn call(
        mut app: impl ServiceExt<
            Request,
            Response = axum::response::Response,
            Error = std::convert::Infallible,
        >,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        let payload = match body {
            Some(value) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Body::from(value.to_string())
            }
            None => Body::empty(),
        };
        let response = app.call(builder.body(payload).unwrap()).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    fn approve_body(sha256: &str, running: &str, target: &str) -> Value {
        json!({
            "sha256": sha256,
            "vendor": "tachyon",
            "model": "TNA-301",
            "running_version": running,
            "target_version": target,
        })
    }

    #[tokio::test]
    async fn downgrade_requires_opt_in_and_then_is_eligible() {
        let root = tempfile::tempdir().unwrap();
        let (app, store, sha256) = open_app(root.path(), b"firmware-image-bytes").await;
        let downgrade = approve_body(&sha256, "1.15.2.55273", "1.15.1.55177");

        let (status, _) = call(
            app.clone(),
            "POST",
            "/api/firmware/approve",
            Some(downgrade.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let query = format!(
            "/api/firmware/eligibility?sha256={sha256}&vendor=tachyon&model=TNA-301\
             &running_version=1.15.2.55273&target_version=1.15.1.55177"
        );
        let (status, body) = call(app.clone(), "GET", &query, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "eligible": false }));

        let mut opted_in = downgrade.clone();
        opted_in["allow_downgrade"] = json!(true);
        let (status, body) =
            call(app.clone(), "POST", "/api/firmware/approve", Some(opted_in)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!({ "approved": true }));

        let action: Option<String> = sqlx::query_scalar(
            "SELECT action FROM audit_events WHERE action = 'firmware.approve_downgrade'",
        )
        .fetch_optional(&store.database)
        .await
        .unwrap();
        assert_eq!(action.as_deref(), Some("firmware.approve_downgrade"));

        let (status, body) = call(app.clone(), "GET", &query, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({ "eligible": true }));

        let mut same_version = approve_body(&sha256, "1.15.1.55177", "1.15.1.55177");
        same_version["allow_downgrade"] = json!(true);
        let (status, _) = call(app, "POST", "/api/firmware/approve", Some(same_version)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}
