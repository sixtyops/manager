mod retry_poll;

use std::{
    cell::Cell,
    future::{pending, ready},
    net::SocketAddr,
};

use axum::http::header;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::{RwLock, oneshot},
    task::JoinHandle,
    time::timeout,
};

use super::*;
use crate::{
    auth,
    bootstrap::{
        HTTP_DRAIN_TIMEOUT, StartupError, drain,
        inventory::{
            Change, MAX_SUBSCRIBERS, SiteFields,
            tests::{device, inventory},
        },
        serve_until_shutdown,
    },
};

struct SocketServer {
    address: SocketAddr,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<Result<(), StartupError>>,
}

impl SocketServer {
    async fn start(inventory: Inventory) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (shutdown, requested) = oneshot::channel();
        let database = inventory.store.database.clone();
        let admission = crate::admission::Service::open(&database).await.unwrap();
        let backups = crate::snapshots::backup_api::Backups::new(
            inventory.store.clone(),
            admission.queue().clone(),
            || crate::admission::clock().utc_ms,
        );
        let origin = format!("http://{address}").parse().unwrap();
        let app = auth::router(
            database.clone(),
            &origin,
            false,
            crate::recovery::web::router(inventory.store.clone()),
            super::super::router(inventory.clone()),
        );
        let task = tokio::spawn(async move {
            serve_until_shutdown(
                listener,
                app,
                async { requested.await.unwrap() },
                drain(
                    &database,
                    admission.pool(),
                    &inventory,
                    &backups,
                    &RwLock::new(()),
                ),
                HTTP_DRAIN_TIMEOUT,
            )
            .await
        });
        Self {
            address,
            shutdown,
            task,
        }
    }

    #[expect(
        deprecated,
        reason = "The test uses the workspace's ring TLS provider."
    )]
    async fn login(&self) -> (reqwest::Client, String) {
        let address = self.address;
        let origin = format!("http://{address}");
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth();
        let client = reqwest::Client::builder()
            .use_preconfigured_tls(tls)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        let password = "websocket test fixture";
        let setup = client
            .post(format!("{origin}/setup"))
            .header(header::ORIGIN, &origin)
            .form(&[
                ("username", "alex.smith"),
                ("new_password", password),
                ("confirm_password", password),
            ])
            .send()
            .await
            .unwrap();
        assert_eq!(setup.status(), StatusCode::SEE_OTHER);
        let login = client
            .post(format!("{origin}/login"))
            .header(header::ORIGIN, &origin)
            .form(&[("username", "alex.smith"), ("password", password)])
            .send()
            .await
            .unwrap();
        assert_eq!(login.status(), StatusCode::SEE_OTHER);
        let cookie = login.headers()[header::SET_COOKIE].to_str().unwrap();
        let (cookie, _) = cookie.split_once(';').unwrap();

        (client, cookie.to_owned())
    }

    async fn subscribe(&self) -> BufReader<TcpStream> {
        let address = self.address;
        let (_, cookie) = self.login().await;
        let mut socket = BufReader::new(TcpStream::connect(address).await.unwrap());
        socket
            .get_mut()
            .write_all(
                format!(
                    "GET /ws HTTP/1.1\r\nHost: {address}\r\nCookie: {cookie}\r\n\
                     Connection: Upgrade\r\nUpgrade: websocket\r\n\
                     Sec-WebSocket-Version: 13\r\n\
                     Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut line = String::new();
        socket.read_line(&mut line).await.unwrap();
        assert!(line.starts_with("HTTP/1.1 101 "));
        loop {
            line.clear();
            assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                return socket;
            }
        }
    }

    async fn stop(self) {
        self.shutdown.send(()).unwrap();
        timeout(HTTP_DRAIN_TIMEOUT + Duration::from_secs(1), self.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn close_releases_the_subscriber_while_a_snapshot_write_is_blocked() {
    const SNAPSHOT_BYTES: usize = 16 * 1024 * 1024;
    let dir = tempfile::tempdir().unwrap();
    let (inventory, actor, site) = inventory(&dir).await;
    inventory
        .change(
            &actor,
            Change::SaveSite(
                Some(site),
                SiteFields {
                    name: Some("x".repeat(SNAPSHOT_BYTES)),
                    location: None,
                    latitude: None,
                    longitude: None,
                },
            ),
        )
        .await
        .unwrap();
    let server = SocketServer::start(inventory.clone()).await;
    let mut socket = timeout(Duration::from_secs(5), server.subscribe())
        .await
        .unwrap();
    assert_eq!(socket.read_u8().await.unwrap(), 0x81);
    assert_eq!(socket.read_u8().await.unwrap(), 127);
    assert!(socket.read_u64().await.unwrap() > SNAPSHOT_BYTES as u64);
    assert_eq!(
        inventory.subscribers.available_permits(),
        MAX_SUBSCRIBERS as usize - 1
    );

    // Send a masked Close frame while the client leaves the snapshot unread.
    socket
        .get_mut()
        .write_all(&[0x88, 0x80, 1, 2, 3, 4])
        .await
        .unwrap();
    timeout(Duration::from_secs(2), inventory.drain_subscribers())
        .await
        .expect("Close must release the permit before the 30-second lag deadline");
    server.stop().await;
}

#[tokio::test]
async fn shutdown_waits_for_an_idle_websocket_to_release_its_permit() {
    let dir = tempfile::tempdir().unwrap();
    let (inventory, _, _) = inventory(&dir).await;
    let server = SocketServer::start(inventory.clone()).await;
    let mut socket = timeout(Duration::from_secs(5), server.subscribe())
        .await
        .unwrap();
    assert_eq!(socket.read_u8().await.unwrap(), 0x81);
    let length = socket.read_u8().await.unwrap();
    let length = match length {
        126 => usize::from(socket.read_u16().await.unwrap()),
        0..=125 => usize::from(length),
        _ => unreachable!(),
    };
    let mut snapshot = vec![0; length];
    socket.read_exact(&mut snapshot).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&snapshot).unwrap()["type"],
        "topology_update"
    );
    assert_eq!(
        inventory.subscribers.available_permits(),
        MAX_SUBSCRIBERS as usize - 1
    );

    let extra_permit = inventory.subscribers.try_acquire().unwrap();
    let shutdown = server.stop();
    tokio::pin!(shutdown);
    assert!(
        timeout(Duration::from_millis(100), &mut shutdown)
            .await
            .is_err(),
        "Shutdown must wait for all subscriber permits"
    );
    assert_eq!(
        timeout(Duration::from_secs(2), socket.read(&mut [0]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    drop(extra_permit);
    shutdown.await;
    assert_eq!(
        inventory.subscribers.available_permits(),
        MAX_SUBSCRIBERS as usize
    );
}

#[derive(Default)]
struct Recorder {
    events: Vec<Value>,
    pause: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
}

impl FrameWriter for Recorder {
    async fn write_frame(&mut self, event: Value, _: Instant) -> bool {
        self.events.push(event);
        if let Some((started, resume)) = self.pause.take() {
            started.send(()).unwrap();
            resume.await.unwrap();
        }
        true
    }
}

impl Recorder {
    fn pause_next_frame(&mut self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (started, writing) = oneshot::channel();
        let (resume, paused) = oneshot::channel();
        self.pause = Some((started, paused));
        (writing, resume)
    }
}

#[tokio::test]
async fn revisions_coalesce_while_a_snapshot_is_in_flight() {
    let dir = tempfile::tempdir().unwrap();
    let (inventory, actor, site) = inventory(&dir).await;
    let id = inventory
        .change(&actor, Change::SaveDevice(None, device(site)))
        .await
        .unwrap();
    let now = Timestamp::now().as_second();
    let mut delivery = Delivery::default();
    let mut revision = inventory.revision.subscribe();
    let mut recorder = Recorder::default();
    let (writing, resume) = recorder.pause_next_frame();

    let current = inventory.topology().await.unwrap();
    let (changed, ()) = tokio::join!(
        delivery.update(current, &mut recorder, || revision.has_changed().unwrap()),
        async {
            writing.await.unwrap();
            inventory.record_status(id, false, now - 2).await.unwrap();
            inventory.record_status(id, true, now - 1).await.unwrap();
            resume.send(()).unwrap();
        }
    );
    assert_eq!(changed, Some(false));
    drop(revision.borrow_and_update());
    assert!(!revision.has_changed().unwrap());

    let caught_up = delivery
        .update(inventory.topology().await.unwrap(), &mut recorder, || {
            revision.has_changed().unwrap()
        })
        .await;
    assert_eq!(caught_up, Some(true));
    assert_eq!(recorder.events.len(), 2);
    assert_eq!(recorder.events[0]["type"], "topology_update");
    assert_eq!(recorder.events[1]["type"], "status.changed");
    assert_eq!(recorder.events[1]["status"], "online");
}

#[tokio::test]
async fn completed_site_snapshot_advances_the_device_baseline_before_next_delta() {
    let dir = tempfile::tempdir().unwrap();
    let (inventory, actor, site) = inventory(&dir).await;
    let id = inventory
        .change(&actor, Change::SaveDevice(None, device(site)))
        .await
        .unwrap();
    let now = Timestamp::now().as_second();
    let mut delivery = Delivery {
        sent: Some(inventory.topology().await.unwrap()),
        ..Delivery::default()
    };

    inventory.record_status(id, false, now - 2).await.unwrap();
    inventory
        .change(
            &actor,
            Change::SaveSite(
                Some(site),
                SiteFields {
                    name: Some("New site name".into()),
                    location: None,
                    latitude: None,
                    longitude: None,
                },
            ),
        )
        .await
        .unwrap();
    let clock = Cell::new(Timestamp::from_second(now + 177).unwrap());
    let mut recorder = Recorder::default();
    let (writing, resume) = recorder.pause_next_frame();

    let current = inventory.topology_at(clock.get()).await.unwrap();
    let (updated, ()) = tokio::join!(delivery.update(current, &mut recorder, || false), async {
        writing.await.unwrap();
        clock.set(Timestamp::from_second(now + 178).unwrap());
        resume.send(()).unwrap();
    });
    assert_eq!(updated, Some(true));
    assert_eq!(
        recorder.events[0]["topology"]["sites"][0]["aps"][0]["status"],
        "offline"
    );

    let caught_up = delivery
        .update(
            inventory.topology_at(clock.get()).await.unwrap(),
            &mut recorder,
            || false,
        )
        .await;
    assert_eq!(caught_up, Some(true));
    assert_eq!(recorder.events[1]["status"], "unknown");
}

#[tokio::test]
async fn status_expires_at_the_boundary_without_a_new_revision() {
    let dir = tempfile::tempdir().unwrap();
    let (inventory, actor, site) = inventory(&dir).await;
    let id = inventory
        .change(&actor, Change::SaveDevice(None, device(site)))
        .await
        .unwrap();
    let observed = Timestamp::now().as_second();
    inventory.record_status(id, true, observed).await.unwrap();
    let revision = inventory.revision.subscribe();
    let before = inventory
        .topology_at(Timestamp::from_second(observed + 179).unwrap())
        .await
        .unwrap();
    assert_eq!(before.expires_at, Some(observed + 180));
    assert_eq!(
        before.devices[&id].status,
        crate::bootstrap::inventory::status::Status::Online
    );
    let mut delivery = Delivery {
        sent: Some(before),
        ..Delivery::default()
    };
    let after = inventory
        .topology_at(Timestamp::from_second(observed + 180).unwrap())
        .await
        .unwrap();
    assert_eq!(after.expires_at, None);

    let mut recorder = Recorder::default();
    let caught_up = delivery
        .update(after, &mut recorder, || revision.has_changed().unwrap())
        .await;
    assert_eq!(caught_up, Some(true));
    assert!(!revision.has_changed().unwrap());
    let [event] = recorder.events.as_slice() else {
        unreachable!()
    };
    assert_eq!(event["type"], "status.changed");
    assert_eq!(event["device_id"], id);
    assert_eq!(event["status"], "unknown");
    assert_eq!(event["last_seen_at"], observed);
}

#[tokio::test]
async fn catch_up_drops_the_continuous_lag_deadline() {
    let start = Instant::now();
    let mut delivery = Delivery::default();
    let deadline = lag_deadline(&mut delivery.deadline, start - Duration::from_secs(29));
    assert!(send_before(deadline, ready(Ok::<_, ()>(()))).await);
    delivery.caught_up();
    let next = lag_deadline(&mut delivery.deadline, start);
    assert_eq!(next - deadline, Duration::from_secs(29));
}

#[tokio::test]
async fn delivery_stops_after_thirty_seconds_of_continuous_lag() {
    let start = Instant::now() - Duration::from_secs(31);
    let mut deadline = None;
    let first = lag_deadline(&mut deadline, start);
    assert!(first - start > MAX_LAG);
    let later = lag_deadline(&mut deadline, Instant::now());
    assert_eq!(later, first);
    assert!(!send_before(later, pending::<Result<(), ()>>()).await);
}
