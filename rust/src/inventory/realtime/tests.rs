use std::{cell::Cell, future::pending};

use tokio::sync::oneshot;

use super::*;
use crate::bootstrap::inventory::{
    Change, SiteFields,
    tests::{device, inventory},
};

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
