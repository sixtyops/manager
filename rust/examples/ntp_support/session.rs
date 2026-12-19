use std::{
    convert::Infallible,
    io,
    net::SocketAddr,
    num::NonZeroUsize,
    time::{Duration, Instant},
};

use axum::{
    Extension, Json, Router, ServiceExt,
    body::{Body, to_bytes},
    extract::{ConnectInfo, Path, Request, State},
    http::{Method, StatusCode, header},
    response::Response,
    routing::post,
};
use jiff::{Timestamp, civil::Weekday, tz::TimeZone};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use zeroize::Zeroizing;

use crate::{
    auth::{self, Admin},
    bootstrap::{
        self,
        inventory::{
            Inventory, InventoryError,
            observation::{PollFence, PollResult},
        },
    },
    queue::{
        ClaimWriter, ClockReading, DispatchFence, LeaseRequest, Queue, ScheduledClaim,
        windows::{ScheduleZone, WindowSettings},
    },
    read_contract::{Credential, Fingerprint, Identity, ReadError, ReadOutcome, Target},
    recovery::SecretStore,
    tachyon,
};

pub type Error = Box<dyn std::error::Error + Send + Sync>;

#[derive(Debug, thiserror::Error)]
#[error("Manager returned HTTP {0} for {1}")]
pub struct RequestStatus(pub StatusCode, pub String);

pub const DISPATCH_LEASE_MS: i64 = 90_000;
pub const IO_BUDGET: Duration = Duration::from_secs(10);

#[derive(Clone, Copy)]
pub enum DispatchStep {
    LeaseClaimed,
    ContextLoaded,
}

pub fn clock() -> ClockReading {
    ClockReading {
        utc_ms: Timestamp::now().as_millisecond(),
        monotonic: Instant::now(),
    }
}

pub fn schedule(start_hour: i8, end_hour: i8) -> WindowSettings<'static> {
    WindowSettings {
        enabled: true,
        zone: ScheduleZone::Named(TimeZone::UTC),
        days: &[
            Weekday::Monday,
            Weekday::Tuesday,
            Weekday::Wednesday,
            Weekday::Thursday,
            Weekday::Friday,
            Weekday::Saturday,
            Weekday::Sunday,
        ],
        start_hour,
        end_hour,
        ramp_minutes: &[120],
        ordinal: NonZeroUsize::MIN.saturating_add(1),
        stored_cutoff: None,
    }
}

pub struct Session {
    pub store: SecretStore,
    pub queue: std::sync::Arc<Queue<ClaimWriter>>,
    pub(crate) inventory: Inventory,
    pub gate: std::sync::Arc<tokio::sync::RwLock<()>>,
    pub app: Router,
    pub cookie: Zeroizing<String>,
    pub(super) origin: String,
}

impl Session {
    pub async fn open(
        pool: &SqlitePool,
        store: SecretStore,
        cookie: Zeroizing<String>,
        origin: &url::Url,
        roots: Vec<x509_cert::Certificate>,
    ) -> Result<Self, Error> {
        let admission = crate::admission::Service::open(pool).await?;
        let queue = admission.example_queue();
        let config_executor = crate::config_jobs::tachyon_executor::TachyonExecutor::new(
            pool.clone(),
            std::sync::Arc::clone(&queue),
            store.clone(),
        );
        let config_worker =
            crate::config_jobs::worker::Worker::production(std::sync::Arc::new(config_executor));
        let config_run = crate::config_jobs::worker::admin_router(
            config_worker,
            pool.clone(),
            std::sync::Arc::clone(&queue),
        );
        let inventory = Inventory::new(store.clone(), admission.job_revision.clone());
        let pin = Router::new()
            .route("/fixture/pin/{id}", post(approve_pin))
            .with_state(inventory.clone());
        let gate = std::sync::Arc::new(tokio::sync::RwLock::new(()));
        let app = auth::router(
            pool.clone(),
            origin,
            false,
            pin.merge(crate::config_preview::router(
                crate::config_preview::approval::Service::new(store.clone())?,
                admission.clone(),
            ))
            .merge(config_run)
            .merge(crate::stop::write_router(pool.clone()))
            .merge(crate::audit::router(pool.clone()))
            .merge(crate::recovery::web::router(store.clone()))
            .merge(crate::arming::admin_router(
                pool.clone(),
                origin,
                roots,
                false,
                bootstrap::connectors::AuditSinkStatus::Disabled,
            )),
            bootstrap::example_inventory_router(inventory.clone())
                .merge(crate::admission::router(admission))
                .merge(crate::stop::read_router(pool.clone()))
                .merge(crate::executor::router(pool.clone()))
                .merge(crate::arming::operator_router(pool.clone(), false)),
        );
        let app = bootstrap::example_write_gate(app, std::sync::Arc::clone(&gate));
        Ok(Self {
            store,
            queue,
            inventory,
            gate,
            app,
            cookie,
            origin: origin.origin().ascii_serialization(),
        })
    }

    pub async fn request(
        &self,
        method: Method,
        path: &str,
        content_type: &str,
        body: Vec<u8>,
        key: Option<&str>,
    ) -> Result<Response, Error> {
        let _permit = std::sync::Arc::clone(&self.gate).read_owned().await;
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::ORIGIN, self.origin.as_str())
            .header(header::CONTENT_TYPE, content_type)
            .header(header::COOKIE, self.cookie.as_str())
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 8080))));
        if let Some(key) = key {
            request = request.header("Idempotency-Key", key);
        }
        let response = call(
            self.app.clone().into_service(),
            request.body(Body::from(body))?,
        )
        .await?;
        if !response.status().is_success() && response.status() != StatusCode::SEE_OTHER {
            return Err(RequestStatus(response.status(), path.to_owned()).into());
        }
        Ok(response)
    }

    pub async fn json(
        &self,
        method: Method,
        path: &str,
        body: Value,
        key: Option<&str>,
    ) -> Result<Value, Error> {
        let response = self
            .request(
                method,
                path,
                "application/json",
                serde_json::to_vec(&body)?,
                key,
            )
            .await?;
        Ok(serde_json::from_slice(
            &to_bytes(response.into_body(), 64 * 1024).await?,
        )?)
    }

    pub async fn observe(
        &self,
        (device, site): (i64, i64),
        target: &Target<'_>,
        credential: &Credential<'_>,
    ) -> Result<(Identity, Timestamp), Error> {
        let ip = target.address.ip().to_canonical().to_string();
        let fence = PollFence {
            device_id: device,
            site_id: site,
            ip: &ip,
            revision: 0,
            secret_version: 1,
        };
        let lease = self.claim_poll(&fence).await?;
        let discovery = Target {
            approved_pin: None,
            ..*target
        };
        let ReadOutcome::TrustPending(pin) = tachyon::poll(discovery, credential).await? else {
            return Err(io::Error::other("Expected certificate discovery").into());
        };
        if target.approved_pin != Some(pin) {
            return Err(
                io::Error::other("Certificate differs from the approved fingerprint").into(),
            );
        }
        self.inventory
            .record_poll_status(
                &self.queue,
                &lease,
                &fence,
                Timestamp::now().as_second(),
                &PollResult::TrustPending(pin),
                clock,
            )
            .await?;
        self.json(
            Method::POST,
            &format!("/fixture/pin/{device}"),
            json!(pin),
            None,
        )
        .await?;
        self.refresh((device, site), target, credential).await
    }

    pub async fn refresh(
        &self,
        (device, site): (i64, i64),
        target: &Target<'_>,
        credential: &Credential<'_>,
    ) -> Result<(Identity, Timestamp), Error> {
        let ip = target.address.ip().to_canonical().to_string();
        let fence = PollFence {
            device_id: device,
            site_id: site,
            ip: &ip,
            revision: 1,
            secret_version: 1,
        };
        let lease = self.claim_poll(&fence).await?;
        let ReadOutcome::Verified {
            identity,
            observed_at,
        } = tachyon::poll(Target { ..*target }, credential).await?
        else {
            return Err(io::Error::other("Expected a verified device").into());
        };
        self.inventory
            .record_poll_status(
                &self.queue,
                &lease,
                &fence,
                observed_at.as_second(),
                &PollResult::Verified {
                    identity: Identity {
                        model: identity.model.clone(),
                        serial: identity.serial.clone(),
                        firmware: identity.firmware.clone(),
                        role: identity.role,
                        interface_macs: identity.interface_macs.clone(),
                        peers: identity.peers.clone(),
                    },
                    discovered: None,
                },
                clock,
            )
            .await?;
        let aps = self
            .json(
                Method::GET,
                &format!("/api/aps?site_id={site}"),
                Value::Null,
                None,
            )
            .await?;
        if !aps["aps"].as_array().is_some_and(|aps| {
            aps.iter().any(|ap| {
                ap["id"] == device
                    && ap["status"] == "online"
                    && ap["last_seen_at"] == observed_at.as_second()
            })
        }) {
            return Err(io::Error::other("Manager did not confirm the verified poll").into());
        }
        Ok((identity, observed_at))
    }

    async fn claim_poll(&self, fence: &PollFence<'_>) -> Result<crate::queue::Lease, Error> {
        let now = clock();
        let request = LeaseRequest::new("tachyon-ntp-observation", now, now.utc_ms + 15_000)?;
        self.queue
            .claim_poll(
                fence.device_id,
                fence.revision,
                &fence.site_id.to_string(),
                &request,
                clock,
            )
            .await?
            .ok_or_else(|| {
                io::Error::other("Could not claim the new device for observation").into()
            })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Keep the approved job and pinned device inputs explicit"
    )]
    pub async fn dispatch(
        &self,
        (site, device, job): (i64, i64, i64),
        settings: &WindowSettings<'_>,
        target: &Target<'_>,
        credential: &Credential<'_>,
        firmware: &str,
        server: &str,
        dispatch_clock: impl Fn() -> ClockReading,
        on_step: impl Fn(DispatchStep),
        on_operation: impl Fn(&'static str, Option<ReadError>),
        check: impl Fn(&Value, &Value, &crate::queue::Lease) -> bool,
    ) -> Result<bool, Error> {
        on_operation("claim dispatch lease", None);
        let now = clock();
        let request =
            LeaseRequest::new("tachyon-ntp-executor", now, now.utc_ms + DISPATCH_LEASE_MS)?;
        let ScheduledClaim::Ready { lease, .. } = self
            .queue
            .claim_scheduled(&site.to_string(), job, &request, clock, settings)
            .await?
        else {
            return Err(io::Error::other("Could not claim the approved job").into());
        };
        on_step(DispatchStep::LeaseClaimed);
        on_operation("load dispatch context", None);
        let (digest, restore_epoch) = self.queue.dispatch_context(&lease).await?;
        on_step(DispatchStep::ContextLoaded);
        let fence = DispatchFence {
            ap_id: device,
            intent_digest: &digest,
            restore_epoch,
        };
        let target = Target {
            deadline: tokio::time::Instant::from_std(now.monotonic)
                + Duration::from_millis(DISPATCH_LEASE_MS.unsigned_abs()),
            ..*target
        };
        Ok(self
            .queue
            .execute_tachyon_ntp_checked(
                &self.store,
                &lease,
                device,
                &fence,
                &target,
                credential,
                firmware,
                server,
                dispatch_clock,
                on_operation,
                |before, desired| check(before, desired, &lease),
            )
            .await?)
    }
}

async fn call(
    mut app: impl ServiceExt<Request, Response = Response, Error = Infallible>,
    req: Request,
) -> Result<Response, Infallible> {
    app.call(req).await
}

async fn approve_pin(
    State(inventory): State<Inventory>,
    Extension(admin): Extension<Admin>,
    Path(id): Path<i64>,
    Json(pin): Json<Fingerprint>,
) -> Result<Json<Value>, InventoryError> {
    inventory.approve_poll_pin(&admin, id, &pin, None).await?;
    Ok(Json(json!({"approved": true})))
}

pub fn deadline() -> tokio::time::Instant {
    tokio::time::Instant::now() + IO_BUDGET
}
