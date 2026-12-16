use std::{cell::Cell, env, future::poll_fn, path::Path, process::Command, task::Poll};

use sqlx::sqlite::SqliteConnectOptions;

use super::*;

struct TestAudit;

impl ClaimAudit for TestAudit {
    async fn record_claim(
        &self,
        connection: &mut SqliteConnection,
        claim: ClaimEvent<'_>,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO test_audit (site_id, generation, job_id, claimed_at) VALUES (?, ?, ?, ?)",
        )
        .bind(claim.site_id)
        .bind(claim.generation)
        .bind(claim.job_id)
        .bind(claim.claimed_at)
        .execute(connection)
        .await?;
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
enum TestError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Sql(#[from] sqlx::Error),
    #[error(transparent)]
    Migration(#[from] sqlx::migrate::MigrateError),
    #[error(transparent)]
    Queue(#[from] QueueError),
    #[error("Expected a ready claim")]
    NoReadyClaim,
    #[error("Expected a recovery claim")]
    NoRecoveryClaim,
}

async fn connect(path: &Path) -> sqlx::Result<SqlitePool> {
    SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .busy_timeout(Duration::from_secs(5)),
    )
    .await
}

async fn setup() -> Result<(tempfile::TempDir, Queue<TestAudit>), TestError> {
    let directory = tempfile::tempdir()?;
    let pool = connect(&directory.path().join("manager.db")).await?;
    sqlx::migrate!().run(&pool).await?;
    sqlx::query(
        "CREATE TABLE test_audit (
            site_id TEXT NOT NULL, generation INTEGER NOT NULL,
            job_id INTEGER NOT NULL, claimed_at INTEGER NOT NULL,
            PRIMARY KEY (site_id, generation)
        )",
    )
    .execute(&pool)
    .await?;
    let queue = Queue::new(pool, TestAudit, || TestClock(Instant::now()).at(0)).await?;
    Ok((directory, queue))
}

fn ready(claim: Option<Claim>) -> Result<Lease, TestError> {
    match claim {
        Some(Claim::Ready(lease)) => Ok(lease),
        _ => Err(TestError::NoReadyClaim),
    }
}

struct TestClock(Instant);

impl TestClock {
    fn at(&self, utc_ms: i64) -> ClockReading {
        ClockReading {
            utc_ms,
            monotonic: self.0 + Duration::from_millis(utc_ms.unsigned_abs()),
        }
    }
}

async fn add_poll_device(pool: &SqlitePool) -> sqlx::Result<i64> {
    let site =
        sqlx::query_scalar::<_, i64>("INSERT INTO sites (name) VALUES ('Test site') RETURNING id")
            .fetch_one(pool)
            .await?;
    sqlx::query(
        "INSERT INTO secret_versions (secret_id, version, state, generation, ciphertext)
         VALUES ('test-ap', 1, 'pending', 1, 'test')",
    )
    .execute(pool)
    .await?;
    sqlx::query_scalar(
        "INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version)
         VALUES (1, '192.0.2.10', ?, 'tachyon', 'TNA-303X', 'ap', 'test-ap', 1)
         RETURNING site_id",
    )
    .bind(site)
    .fetch_one(pool)
    .await
}

#[tokio::test]
async fn poll_budget_accounts_for_time_spent_claiming_the_site() -> Result<(), TestError> {
    let (_directory, queue) = setup().await?;
    let site = add_poll_device(&queue.pool).await?.to_string();
    let clock = TestClock(Instant::now());
    let request = LeaseRequest::new("poller", clock.at(100), 400)?;

    let lease = queue
        .claim_poll(1, 0, &site, &request, || clock.at(380))
        .await?
        .ok_or(TestError::NoReadyClaim)?;

    assert_eq!(
        lease.remaining_budget(clock.at(390).monotonic),
        Duration::from_millis(10)
    );
    assert_eq!(
        lease.remaining_budget(clock.at(400).monotonic),
        Duration::ZERO
    );
    Ok(())
}

#[tokio::test]
async fn poll_claim_readback_matches_device_and_operation_key() -> Result<(), TestError> {
    let (_directory, queue) = setup().await?;
    let site = add_poll_device(&queue.pool).await?.to_string();
    let clock = TestClock(Instant::now());
    let request = LeaseRequest::new("poller", clock.at(100), 400)?;
    sqlx::raw_sql(
        "CREATE TABLE commit_check (
             site_id INTEGER REFERENCES sites(id) DEFERRABLE INITIALLY DEFERRED
         );
         CREATE TRIGGER reject_poll_claim AFTER INSERT ON queue_poll_jobs
         BEGIN INSERT INTO commit_check VALUES (-1); END;",
    )
    .execute(&queue.pool)
    .await?;
    assert!(matches!(
        queue
            .claim_poll(1, 0, &site, &request, || clock.at(100))
            .await,
        Err(QueueError::Commit(_))
    ));

    sqlx::query("DROP TRIGGER reject_poll_claim")
        .execute(&queue.pool)
        .await?;
    let mut lease = queue
        .claim_poll(1, 0, &site, &request, || clock.at(100))
        .await?
        .ok_or(TestError::NoReadyClaim)?;
    assert_eq!(queue.read_poll_claim(1, 0, &lease).await?, Some(true));
    assert_eq!(queue.read_poll_claim(1, 1, &lease).await?, Some(false));
    assert_eq!(queue.read_poll_claim(2, 0, &lease).await?, None);
    lease.deadline.poll_key = Some("different-key".into());
    assert_eq!(queue.read_poll_claim(1, 0, &lease).await?, None);
    Ok(())
}

#[tokio::test]
async fn poll_cleanup_preserves_a_reacquired_deadline() -> Result<(), TestError> {
    let (_directory, queue) = setup().await?;
    let site = add_poll_device(&queue.pool).await?.to_string();
    let clock = TestClock(Instant::now());
    let request = LeaseRequest::new("poller", clock.at(100), 400)?;
    let mut lease = queue
        .claim_poll(1, 0, &site, &request, || clock.at(100))
        .await?
        .ok_or(TestError::NoReadyClaim)?;
    lease.deadline.instant = clock.at(399).monotonic;
    queue.forget_poll(&lease).await;
    assert_eq!(
        queue.lease_deadline(&site, lease.generation()).await?,
        clock.at(400).monotonic
    );
    Ok(())
}

#[tokio::test]
async fn prune_retires_a_deleted_devices_poll_at_monotonic_expiry() -> Result<(), TestError> {
    let (_directory, queue) = setup().await?;
    let site = add_poll_device(&queue.pool).await?.to_string();
    let clock = TestClock(Instant::now());
    let request = LeaseRequest::new("poller", clock.at(100), 400)?;
    let lease = queue
        .claim_poll(1, 0, &site, &request, || clock.at(100))
        .await?
        .ok_or(TestError::NoReadyClaim)?;
    sqlx::query("DELETE FROM devices WHERE id = 1")
        .execute(&queue.pool)
        .await?;

    let state = || {
        sqlx::query_scalar::<_, String>("SELECT state FROM queue_jobs WHERE id = ?")
            .bind(lease.job_id())
            .fetch_optional(&queue.pool)
    };
    queue
        .prune_polls(ClockReading {
            utc_ms: 50_000,
            ..clock.at(399)
        })
        .await?;
    assert_eq!(state().await?.as_deref(), Some("claimed"));

    queue.prune_polls(clock.at(400)).await?;
    assert_eq!(state().await?.as_deref(), Some("failed"));
    let active: Option<i64> =
        sqlx::query_scalar("SELECT job_id FROM queue_site_leases WHERE site_id = ?")
            .bind(site)
            .fetch_one(&queue.pool)
            .await?;
    assert!(active.is_none());

    queue.prune_polls(clock.at(180_401)).await?;
    assert_eq!(state().await?, None);
    Ok(())
}

#[tokio::test]
async fn write_claim_waits_for_poll_expiry_then_skips_the_poll_job() -> Result<(), TestError> {
    let (_directory, queue) = setup().await?;
    let site = add_poll_device(&queue.pool).await?.to_string();
    let clock = TestClock(Instant::now());
    let poll_request = LeaseRequest::new("poller", clock.at(100), 400)?;
    let writer = LeaseRequest::new("writer", clock.at(100), 500)?;
    let write_job = queue.enqueue("write", &site, 100).await?;
    let poll = queue
        .claim_poll(1, 0, &site, &poll_request, || clock.at(100))
        .await?
        .ok_or(TestError::NoReadyClaim)?;

    assert!(
        queue
            .claim(&site, &writer, || clock.at(399))
            .await?
            .is_none()
    );
    assert!(
        queue
            .current_claim(&site, &poll_request, || clock.at(399))
            .await?
            .is_none()
    );
    assert!(matches!(
        queue
            .transition(&poll, || clock.at(399), Transition::RecordDispatch)
            .await,
        Err(QueueError::TransitionRejected)
    ));

    let write = ready(queue.claim(&site, &writer, || clock.at(400)).await?)?;
    assert_eq!(write.job_id(), write_job);
    assert!(write.generation() > poll.generation());
    let state: String = sqlx::query_scalar("SELECT state FROM queue_jobs WHERE id = ?")
        .bind(poll.job_id())
        .fetch_one(&queue.pool)
        .await?;
    assert_eq!(state, "failed");
    Ok(())
}

#[tokio::test]
async fn poll_claim_leaves_pending_write_recovery_for_the_writer() -> Result<(), TestError> {
    let (_directory, queue) = setup().await?;
    let site = add_poll_device(&queue.pool).await?.to_string();
    let clock = TestClock(Instant::now());
    let writer = LeaseRequest::new("writer", clock.at(100), 400)?;
    let poller = LeaseRequest::new("poller", clock.at(100), 500)?;
    let write_job = queue.enqueue("write", &site, 100).await?;
    let write = ready(queue.claim(&site, &writer, || clock.at(100)).await?)?;
    queue
        .transition(&write, || clock.at(101), Transition::RecordDispatch)
        .await?;

    assert!(
        queue
            .claim_poll(1, 0, &site, &poller, || clock.at(399))
            .await?
            .is_none()
    );
    assert!(
        queue
            .claim_poll(1, 0, &site, &poller, || clock.at(400))
            .await?
            .is_none()
    );

    let Some(Claim::Recover(recovery)) = queue.claim(&site, &poller, || clock.at(400)).await?
    else {
        return Err(TestError::NoRecoveryClaim);
    };
    assert_eq!(recovery.job_id(), write_job);
    Ok(())
}

#[tokio::test]
async fn racing_workers_share_one_job_and_one_lease_across_restart() -> Result<(), TestError> {
    let (directory, first) = setup().await?;
    let clock = TestClock(Instant::now());
    let path = directory.path().join("manager.db");
    let (a, b) = tokio::join!(
        first.enqueue("poll:ap-1:cycle-9", "site-1", 50),
        first.enqueue("poll:ap-1:cycle-9", "site-1", 50)
    );
    let job_id = a?;
    assert_eq!(job_id, b?);
    let other_job = first.enqueue("poll:ap-2:cycle-9", "site-1", 51).await?;
    let first_request = LeaseRequest::new("worker-a", clock.at(100), 300)?;
    let second_request = LeaseRequest::new("worker-b", clock.at(100), 300)?;
    let (a, b) = tokio::join!(
        first.claim("site-1", &first_request, || clock.at(100)),
        first.claim("site-1", &second_request, || clock.at(100))
    );
    let (a, b) = (a?, b?);
    assert_ne!(a.is_some(), b.is_some());
    let mut old = ready(a.or(b))?;
    assert_eq!(old.job_id(), job_id);
    assert_eq!(old.generation(), 1);
    assert_eq!(old.expires_at(), 300);
    let state: String = sqlx::query_scalar("SELECT state FROM queue_jobs WHERE id = ?")
        .bind(other_job)
        .fetch_one(&first.pool)
        .await?;
    assert_eq!(state, "queued");
    first.pool.close().await;
    drop(first);

    let restarted = Queue::new(connect(&path).await?, TestAudit, || clock.at(198)).await?;
    assert_eq!(restarted.job_id("poll:ap-1:cycle-9").await?, Some(job_id));
    assert_eq!(
        restarted
            .enqueue("poll:ap-1:cycle-9", "site-1", 198)
            .await?,
        job_id
    );
    let request = LeaseRequest::new("worker-c", clock.at(299), 400)?;
    assert!(
        restarted
            .claim("site-1", &request, || ClockReading {
                utc_ms: 350,
                monotonic: clock.at(299).monotonic,
            })
            .await?
            .is_none()
    );
    let current = ready(
        restarted
            .claim("site-1", &request, || clock.at(300))
            .await?,
    )?;
    assert_eq!(current.job_id(), job_id);
    assert_eq!(current.generation(), 2);

    old.owner.clone_from(&current.owner);
    assert!(matches!(
        restarted
            .transition(&old, || clock.at(301), Transition::Complete)
            .await,
        Err(QueueError::TransitionRejected)
    ));
    let stored = ready(
        restarted
            .current_claim("site-1", &request, || clock.at(301))
            .await?,
    )?;
    assert_eq!(stored.generation(), current.generation());
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM test_audit")
        .fetch_one(&restarted.pool)
        .await?;
    assert_eq!(count, 2);
    Ok(())
}

#[tokio::test]
async fn concurrent_opens_allow_only_one_queue_adapter() -> Result<(), TestError> {
    let (directory, queue) = setup().await?;
    let path = directory.path().join("manager.db");
    let pool = connect(&path).await?;
    let other_pool = connect(&path).await?;
    let clock = TestClock(Instant::now());
    assert!(matches!(
        Queue::new(pool.clone(), TestAudit, || clock.at(0)).await,
        Err(QueueError::AlreadyOpen)
    ));
    drop(queue);

    let (a, b) = tokio::join!(
        Queue::new(pool, TestAudit, || clock.at(0)),
        Queue::new(other_pool, TestAudit, || clock.at(0)),
    );
    assert!(matches!(
        (a, b),
        (Ok(_), Err(QueueError::AlreadyOpen)) | (Err(QueueError::AlreadyOpen), Ok(_))
    ));
    Ok(())
}

#[tokio::test]
async fn second_queue_process_cannot_open_the_data_directory() -> Result<(), TestError> {
    const CHILD_DB: &str = "MANAGER_QUEUE_LOCK_TEST_CHILD_DB";
    if let Some(path) = env::var_os(CHILD_DB) {
        let pool = connect(Path::new(&path)).await?;
        assert!(matches!(
            Queue::new(pool, TestAudit, || TestClock(Instant::now()).at(0)).await,
            Err(QueueError::AlreadyOpen)
        ));
        return Ok(());
    }

    let (directory, owner) = setup().await?;
    let child = Command::new(env::current_exe()?)
        .args([
            "--exact",
            "queue::tests::second_queue_process_cannot_open_the_data_directory",
        ])
        .env(CHILD_DB, directory.path().join("manager.db"))
        .output()?;
    drop(owner);
    let output = String::from_utf8_lossy(&child.stdout);
    assert!(child.status.success(), "{output}");
    assert!(output.contains("1 passed"), "{output}");
    Ok(())
}

#[tokio::test]
async fn expired_dispatch_requires_readback_before_another_dispatch() -> Result<(), TestError> {
    let (directory, queue) = setup().await?;
    let clock = TestClock(Instant::now());
    let job_id = queue.enqueue("change-ap", "site-1", 90).await?;
    let next_id = queue.enqueue("change-cpe", "site-1", 91).await?;
    let request = LeaseRequest::new("worker-a", clock.at(100), 200)?;
    let lease = ready(queue.claim("site-1", &request, || clock.at(100)).await?)?;
    queue
        .transition(&lease, || clock.at(101), Transition::RecordDispatch)
        .await?;
    assert!(matches!(
        queue
            .current_claim("site-1", &request, || clock.at(102))
            .await?,
        Some(Claim::DispatchRecorded(_))
    ));
    assert!(matches!(
        queue
            .transition(&lease, || clock.at(200), Transition::Complete)
            .await,
        Err(QueueError::TransitionRejected)
    ));
    queue.pool.close().await;
    drop(queue);
    let pool = connect(&directory.path().join("manager.db")).await?;
    let restarted = Queue::new(pool, TestAudit, || clock.at(200)).await?;

    let request = LeaseRequest::new("worker-b", clock.at(200), 300)?;
    let Some(Claim::Recover(recovery)) = restarted
        .claim("site-1", &request, || clock.at(200))
        .await?
    else {
        return Err(TestError::NoRecoveryClaim);
    };
    assert_eq!(recovery.job_id(), job_id);
    assert_eq!(recovery.generation(), lease.generation() + 1);
    assert!(matches!(
        restarted
            .transition(&recovery, || clock.at(201), Transition::RecordDispatch)
            .await,
        Err(QueueError::TransitionRejected)
    ));
    assert!(matches!(
        restarted
            .transition(&recovery, || clock.at(201), Transition::Requeue)
            .await,
        Err(QueueError::TransitionRejected)
    ));
    restarted
        .transition(&recovery, || clock.at(202), Transition::ConfirmNoEffect)
        .await?;
    restarted
        .transition(&recovery, || clock.at(203), Transition::RecordDispatch)
        .await?;
    restarted
        .transition(&recovery, || clock.at(204), Transition::Complete)
        .await?;

    let request = LeaseRequest::new("worker-c", clock.at(205), 300)?;
    let next = ready(
        restarted
            .claim("site-1", &request, || clock.at(205))
            .await?,
    )?;
    assert_eq!(next.job_id(), next_id);
    assert_eq!(next.generation(), 3);
    assert_eq!(restarted.enqueue("change-ap", "site-1", 206).await?, job_id);
    Ok(())
}

#[tokio::test]
async fn site_leases_are_independent_and_requeue_releases_ownership() -> Result<(), TestError> {
    let (_directory, queue) = setup().await?;
    let clock = TestClock(Instant::now());
    queue.enqueue("poll-a", "site-a", 100).await?;
    queue.enqueue("poll-b", "site-b", 100).await?;
    let first = LeaseRequest::new("worker-a", clock.at(101), 200)?;
    let second = LeaseRequest::new("worker-b", clock.at(102), 200)?;
    let a = ready(queue.claim("site-a", &first, || clock.at(101)).await?)?;
    let b = ready(queue.claim("site-b", &second, || clock.at(102)).await?)?;
    assert_eq!(b.generation(), 1);
    queue
        .transition(&a, || clock.at(103), Transition::Requeue)
        .await?;
    assert!(
        queue
            .current_claim("site-a", &first, || clock.at(104))
            .await?
            .is_none()
    );
    let next_request = LeaseRequest::new("worker-c", clock.at(104), 200)?;
    let next = ready(
        queue
            .claim("site-a", &next_request, || clock.at(104))
            .await?,
    )?;
    assert_eq!(next.job_id(), a.job_id());
    assert_eq!(next.generation(), 2);
    assert!(
        queue
            .current_claim("site-b", &second, || clock.at(104))
            .await?
            .is_some()
    );
    Ok(())
}

#[tokio::test]
async fn failed_audit_leaves_no_lease_or_generation() -> Result<(), TestError> {
    let (_directory, queue) = setup().await?;
    let clock = TestClock(Instant::now());
    let job_id = queue.enqueue("poll-a", "site-a", 100).await?;
    sqlx::query(
        "CREATE TRIGGER refuse_claim BEFORE INSERT ON test_audit
         BEGIN SELECT RAISE(ABORT, 'test audit failure'); END",
    )
    .execute(&queue.pool)
    .await?;
    let request = LeaseRequest::new("worker-a", clock.at(101), 200)?;
    assert!(matches!(
        queue.claim("site-a", &request, || clock.at(101)).await,
        Err(QueueError::Storage(_))
    ));
    assert!(
        queue
            .current_claim("site-a", &request, || clock.at(102))
            .await?
            .is_none()
    );
    let state: String = sqlx::query_scalar("SELECT state FROM queue_jobs WHERE id = ?")
        .bind(job_id)
        .fetch_one(&queue.pool)
        .await?;
    assert_eq!(state, "queued");
    sqlx::query("DROP TRIGGER refuse_claim")
        .execute(&queue.pool)
        .await?;
    let next_request = LeaseRequest::new("worker-b", clock.at(103), 200)?;
    let lease = ready(
        queue
            .claim("site-a", &next_request, || clock.at(103))
            .await?,
    )?;
    assert_eq!(lease.generation(), 1);
    Ok(())
}

async fn seed_jobs(queue: &Queue<TestAudit>, state: &str, count: i64) -> sqlx::Result<()> {
    sqlx::query(
        "WITH RECURSIVE seed(n) AS (
             VALUES(1) UNION ALL SELECT n + 1 FROM seed WHERE n < ?
         )
         INSERT INTO queue_jobs (operation_key, site_id, state, created_at, updated_at)
         SELECT 'seed-' || n, 'site-a', ?, 100, 100 FROM seed",
    )
    .bind(count)
    .bind(state)
    .execute(&queue.pool)
    .await?;
    Ok(())
}

#[tokio::test]
async fn concurrent_admission_respects_capacity_and_duplicates_still_resolve()
-> Result<(), TestError> {
    let (_directory, queue) = setup().await?;
    seed_jobs(&queue, "queued", MAX_QUEUED_JOBS - 1).await?;
    let (a, b) = tokio::join!(
        queue.enqueue("poll-a", "site-a", 101),
        queue.enqueue("poll-b", "site-b", 101),
    );
    assert!(matches!(
        (&a, &b),
        (Ok(_), Err(QueueError::Full)) | (Err(QueueError::Full), Ok(_))
    ));
    assert_eq!(
        Some(queue.enqueue("seed-1", "site-a", 102).await?),
        queue.job_id("seed-1").await?,
    );
    Ok(())
}

#[tokio::test]
async fn held_jobs_do_not_count_toward_admission_capacity() -> Result<(), TestError> {
    let (_directory, queue) = setup().await?;
    seed_jobs(&queue, "held", 10_000).await?;
    let job = queue.enqueue("poll-a", "site-b", 101).await?;
    assert_eq!(queue.job_id("poll-a").await?, Some(job));
    Ok(())
}

#[tokio::test]
async fn requeue_cannot_exceed_capacity() -> Result<(), TestError> {
    let (_directory, queue) = setup().await?;
    let clock = TestClock(Instant::now());
    queue.enqueue("poll-a", "site-a", 100).await?;
    let request = LeaseRequest::new("worker-a", clock.at(101), 200)?;
    let lease = ready(queue.claim("site-a", &request, || clock.at(101)).await?)?;
    seed_jobs(&queue, "queued", MAX_QUEUED_JOBS).await?;
    assert!(matches!(
        queue
            .transition(&lease, || clock.at(102), Transition::Requeue)
            .await,
        Err(QueueError::TransitionRejected)
    ));
    assert!(
        queue
            .current_claim("site-a", &request, || clock.at(103))
            .await?
            .is_some()
    );
    Ok(())
}

#[tokio::test]
async fn dispatch_rejects_a_lease_that_expires_while_waiting_for_the_write_lock()
-> Result<(), TestError> {
    let (directory, queue) = setup().await?;
    let clock = TestClock(Instant::now());
    queue.enqueue("poll-a", "site-a", 100).await?;
    let request = LeaseRequest::new("worker-a", clock.at(101), 200)?;
    let lease = ready(queue.claim("site-a", &request, || clock.at(101)).await?)?;
    let other = connect(&directory.path().join("manager.db")).await?;
    let lock = other.begin_with("BEGIN IMMEDIATE").await?;

    let monotonic = Cell::new(clock.at(199).monotonic);
    let dispatch = queue.transition(
        &lease,
        || ClockReading {
            utc_ms: 199,
            monotonic: monotonic.get(),
        },
        Transition::RecordDispatch,
    );
    tokio::pin!(dispatch);
    poll_fn(|cx| {
        assert!(dispatch.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    monotonic.set(clock.at(201).monotonic);
    lock.rollback().await?;

    assert!(matches!(
        dispatch.await,
        Err(QueueError::TransitionRejected)
    ));
    let state: String = sqlx::query_scalar("SELECT state FROM queue_jobs WHERE id = ?")
        .bind(lease.job_id())
        .fetch_one(&queue.pool)
        .await?;
    assert_eq!(state, "claimed");
    Ok(())
}

#[tokio::test]
async fn utc_adjustments_do_not_change_when_a_running_lease_expires() -> Result<(), TestError> {
    let (_directory, queue) = setup().await?;
    let clock = TestClock(Instant::now());
    queue.enqueue("poll-a", "site-a", 100).await?;
    let request = LeaseRequest::new("worker-a", clock.at(101), 200)?;
    let lease = ready(queue.claim("site-a", &request, || clock.at(101)).await?)?;
    let after_forward_jump = || ClockReading {
        utc_ms: 300,
        monotonic: clock.at(199).monotonic,
    };
    let replacement = LeaseRequest::new("worker-b", after_forward_jump(), 400)?;
    assert!(
        queue
            .claim("site-a", &replacement, after_forward_jump)
            .await?
            .is_none()
    );
    assert!(
        queue
            .current_claim("site-a", &request, after_forward_jump)
            .await?
            .is_some()
    );
    queue
        .transition(&lease, after_forward_jump, Transition::RecordDispatch)
        .await?;

    let after_backward_jump = || ClockReading {
        utc_ms: 90,
        monotonic: clock.at(201).monotonic,
    };
    assert!(
        queue
            .current_claim("site-a", &request, after_backward_jump)
            .await?
            .is_none()
    );
    assert!(matches!(
        queue
            .transition(&lease, after_backward_jump, Transition::Complete)
            .await,
        Err(QueueError::TransitionRejected)
    ));
    let replacement = LeaseRequest::new("worker-b", after_backward_jump(), 300)?;
    let Some(Claim::Recover(recovery)) = queue
        .claim("site-a", &replacement, after_backward_jump)
        .await?
    else {
        return Err(TestError::NoRecoveryClaim);
    };
    assert_eq!(recovery.job_id(), lease.job_id());
    assert_eq!(recovery.generation(), lease.generation() + 1);
    Ok(())
}

fn window_settings(enabled: bool) -> WindowSettings<'static> {
    WindowSettings {
        enabled,
        zone: windows::ScheduleZone::Named(jiff::tz::TimeZone::UTC),
        days: &[jiff::civil::Weekday::Monday],
        start_hour: 10,
        end_hour: 13,
        ramp_minutes: &[30, 120],
        ordinal: std::num::NonZeroUsize::MIN,
        stored_cutoff: None,
    }
}

#[tokio::test]
async fn scheduled_claim_defers_at_cutoff_without_taking_a_lease() -> Result<(), TestError> {
    let (_directory, queue) = setup().await?;
    let local_start = 1_768_212_000_000; // 2026-01-12 10:00 UTC
    let cutoff = local_start + 30 * 60_000;
    let base = Instant::now();
    let clock = |utc_ms| ClockReading {
        utc_ms,
        monotonic: base,
    };
    let request = LeaseRequest::new("worker", clock(local_start), cutoff + 60_000)?;
    let settings = window_settings(true);
    let job_id = queue.enqueue("scheduled", "site", local_start).await?;

    assert!(matches!(
        queue
            .claim_scheduled(
                "site",
                job_id,
                &request,
                || clock(local_start),
                &window_settings(false)
            )
            .await?,
        ScheduledClaim::Disabled
    ));

    let next_monday = local_start + 7 * 24 * 60 * 60_000;
    assert!(matches!(
        queue.claim_scheduled("site", job_id, &request, || clock(cutoff), &settings).await?,
        ScheduledClaim::Deferred { next_start_utc_ms } if next_start_utc_ms == next_monday
    ));

    let claim = queue
        .claim_scheduled("site", job_id, &request, || clock(cutoff - 1), &settings)
        .await?;
    let ScheduledClaim::Ready { lease, window } = claim else {
        return Err(TestError::NoReadyClaim);
    };
    assert_eq!(lease.generation(), 1);
    assert_eq!(lease.job_id(), job_id);
    assert_eq!(window.cutoff_utc_ms, cutoff);
    Ok(())
}

#[tokio::test]
async fn scheduled_claim_does_not_use_later_jobs_cutoff() -> Result<(), TestError> {
    let (_directory, queue) = setup().await?;
    let local_start = 1_768_212_000_000; // 2026-01-12 10:00 UTC
    let clock = TestClock(Instant::now());
    let now = clock.at(local_start + 60 * 60_000);
    let request = LeaseRequest::new("worker", now, now.utc_ms + 60_000)?;
    let first = queue.enqueue("scheduled-a", "site", local_start).await?;
    let second = queue.enqueue("scheduled-b", "site", local_start).await?;
    let first_settings = window_settings(true);
    let second_settings = WindowSettings {
        ordinal: std::num::NonZeroUsize::MIN.saturating_add(1),
        ..window_settings(true)
    };

    assert!(matches!(
        queue
            .claim_scheduled("site", first, &request, || now, &first_settings)
            .await?,
        ScheduledClaim::Deferred { .. }
    ));
    assert!(matches!(
        queue
            .claim_scheduled("site", second, &request, || now, &second_settings)
            .await?,
        ScheduledClaim::Unavailable
    ));
    assert!(
        queue
            .current_claim("site", &request, || now)
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn scheduled_claim_leaves_readback_available_outside_the_window() -> Result<(), TestError> {
    let (_directory, queue) = setup().await?;
    let clock = TestClock(Instant::now());
    let request = LeaseRequest::new("first", clock.at(0), 50)?;
    let job_id = queue.enqueue("scheduled", "site", 0).await?;
    let lease = ready(queue.claim("site", &request, || clock.at(0)).await?)?;
    queue
        .transition(&lease, || clock.at(1), Transition::RecordDispatch)
        .await?;
    let next_job = queue.enqueue("next-scheduled", "site", 1).await?;

    let request = LeaseRequest::new("second", clock.at(50), 100)?;
    let claim = queue
        .claim_scheduled(
            "site",
            next_job,
            &request,
            || clock.at(50),
            &window_settings(true),
        )
        .await?;
    let ScheduledClaim::Recover(lease) = claim else {
        return Err(TestError::NoRecoveryClaim);
    };
    assert_eq!(lease.job_id(), job_id);
    assert_eq!(lease.generation(), 2);
    Ok(())
}

#[tokio::test]
async fn backup_and_poll_share_the_device_permit_after_a_site_move() -> Result<(), TestError> {
    let (_directory, queue) = setup().await?;
    let original_site = add_poll_device(&queue.pool).await?.to_string();
    let new_site: i64 =
        sqlx::query_scalar("INSERT INTO sites (name) VALUES ('New site') RETURNING id")
            .fetch_one(&queue.pool)
            .await?;
    let clock = TestClock(Instant::now());
    let first = LeaseRequest::new("poll", clock.at(0), 100)?;
    assert!(
        queue
            .claim_poll(1, 0, &original_site, &first, || clock.at(0))
            .await?
            .is_some()
    );

    sqlx::query("UPDATE devices SET site_id = ?, poll_revision = 1 WHERE id = 1")
        .bind(new_site)
        .execute(&queue.pool)
        .await?;
    let request = LeaseRequest::new("backup", clock.at(10), 200)?;
    let key = "backup:1:1:move";
    let site = new_site.to_string();
    assert!(
        queue
            .claim_backup(1, &site, key, &request, || clock.at(10))
            .await?
            .is_none()
    );
    assert!(
        queue
            .claim_poll(1, 1, &site, &request, || clock.at(10))
            .await?
            .is_none()
    );
    assert!(
        queue
            .claim_backup(1, &site, key, &request, || clock.at(100))
            .await?
            .is_some()
    );

    sqlx::query("UPDATE devices SET site_id = ?, poll_revision = 2 WHERE id = 1")
        .bind(&original_site)
        .execute(&queue.pool)
        .await?;
    let poll = LeaseRequest::new("second-poll", clock.at(110), 300)?;
    assert!(
        queue
            .claim_poll(1, 2, &original_site, &poll, || clock.at(110))
            .await?
            .is_none()
    );
    assert!(
        queue
            .claim_backup(1, &original_site, "backup:1:1:other", &poll, || clock
                .at(110))
            .await?
            .is_none()
    );
    assert!(
        queue
            .claim_poll(1, 2, &original_site, &poll, || clock.at(200))
            .await?
            .is_some()
    );
    assert_eq!(
        queue.backup_status(key, || clock.at(200)).await?,
        backup::BackupStatus::Retryable
    );
    Ok(())
}

#[tokio::test]
async fn expired_backup_allows_same_key_retry_and_fences_stale_completion() -> Result<(), TestError>
{
    use backup::{BackupFailure, BackupOutcome, BackupStatus, retry_latest};

    let (_directory, queue) = setup().await?;
    let site = add_poll_device(&queue.pool).await?.to_string();
    let key = "backup:1:1:retry";
    let clock = TestClock(Instant::now());
    let request = LeaseRequest::new("first", clock.at(0), 100)?;
    let expired = queue
        .claim_backup(1, &site, key, &request, || clock.at(0))
        .await?
        .ok_or(TestError::NoReadyClaim)?;
    assert_eq!(
        queue.backup_status(key, || clock.at(99)).await?,
        BackupStatus::Pending
    );
    let jumped = ClockReading {
        utc_ms: -1000,
        monotonic: clock.at(100).monotonic,
    };
    assert_eq!(
        queue.backup_status(key, || jumped).await?,
        BackupStatus::Retryable
    );

    let request = LeaseRequest::new("second", clock.at(100), 200)?;
    let lease = queue
        .claim_backup(1, &site, key, &request, || clock.at(100))
        .await?
        .ok_or(TestError::NoReadyClaim)?;
    let mut tx = queue.pool.begin_with("BEGIN IMMEDIATE").await?;
    let result = BackupOutcome::Failed {
        code: BackupFailure::ReadFailed,
    };
    assert!(matches!(
        queue
            .finish_backup(&mut tx, &expired, &result, clock.at(101))
            .await,
        Err(QueueError::TransitionRejected)
    ));
    queue
        .finish_backup(&mut tx, &lease, &result, clock.at(101))
        .await?;
    assert_eq!(
        queue.lease_deadline(&site, lease.generation()).await?,
        clock.at(200).monotonic
    );
    tx.rollback().await?;
    assert_eq!(
        queue.backup_status(key, || clock.at(101)).await?,
        BackupStatus::Pending
    );
    let mut tx = queue.pool.begin_with("BEGIN IMMEDIATE").await?;
    queue
        .finish_backup(&mut tx, &lease, &result, clock.at(101))
        .await?;
    tx.commit().await?;
    queue.forget_backup(&expired).await;
    assert!(
        queue
            .lease_deadline(&site, lease.generation())
            .await
            .is_ok()
    );
    queue.forget_backup(&lease).await;
    assert!(matches!(
        queue.lease_deadline(&site, lease.generation()).await,
        Err(QueueError::MissingDeadline)
    ));

    let replay = queue.backup_status(key, || clock.at(102)).await?;
    assert_eq!(
        replay,
        BackupStatus::Finished(r#"{"state":"failed","code":"read_failed"}"#.into())
    );
    assert!(
        queue
            .claim_backup(1, &site, key, &request, || clock.at(102))
            .await?
            .is_none()
    );
    assert_eq!(queue.backup_status(key, || clock.at(102)).await?, replay);
    let at_skew_limit = 101 - retry_latest(0);
    assert_eq!(
        queue.backup_status(key, || clock.at(at_skew_limit)).await?,
        replay
    );
    assert_eq!(
        queue
            .backup_status(key, || clock.at(at_skew_limit - 1))
            .await?,
        BackupStatus::Missing
    );
    Ok(())
}

#[tokio::test]
async fn backup_capacity_preserves_replay_until_the_retry_window_ends() -> Result<(), TestError> {
    use backup::{BackupStatus, MAX_BACKUP_RECORDS, retry_cutoff};

    let (_directory, queue) = setup().await?;
    let site = add_poll_device(&queue.pool).await?.to_string();
    sqlx::query(
        "WITH RECURSIVE ids(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM ids WHERE n < ?)
         INSERT INTO queue_jobs (id, operation_key, site_id, state, created_at, updated_at)
         SELECT n, 'backup:1:1:' || n, ?, 'failed', 0, 0 FROM ids",
    )
    .bind(MAX_BACKUP_RECORDS)
    .bind(&site)
    .execute(&queue.pool)
    .await?;
    sqlx::query(
        r#"INSERT INTO queue_backup_jobs (job_id, device_id, result)
           SELECT id, 1, '{"state":"failed","code":"read_failed"}' FROM queue_jobs"#,
    )
    .execute(&queue.pool)
    .await?;

    let expiry = -retry_cutoff(0);
    let clock = TestClock(Instant::now());
    let request = LeaseRequest::new("backup", clock.at(expiry - 1), expiry + 100)?;
    let key = "backup:1:1:1";
    assert!(matches!(
        queue.backup_status(key, || clock.at(expiry - 1)).await?,
        BackupStatus::Finished(_)
    ));
    assert!(
        queue
            .claim_backup(1, &site, "backup:1:1:new", &request, || clock
                .at(expiry - 1))
            .await?
            .is_none()
    );
    assert_eq!(
        queue.backup_status(key, || clock.at(expiry)).await?,
        BackupStatus::Missing
    );
    assert!(
        queue
            .claim_backup(1, &site, key, &request, || clock.at(expiry))
            .await?
            .is_some()
    );
    let records: i64 = sqlx::query_scalar("SELECT count(*) FROM queue_backup_jobs")
        .fetch_one(&queue.pool)
        .await?;
    assert_eq!(records, 1);
    Ok(())
}

#[tokio::test]
async fn backup_at_capacity_reclaims_an_expired_lease_at_another_site() -> Result<(), TestError> {
    use backup::{BackupStatus, MAX_BACKUP_RECORDS};

    let (_directory, queue) = setup().await?;
    let site = add_poll_device(&queue.pool).await?.to_string();
    let other_site: i64 =
        sqlx::query_scalar("INSERT INTO sites (name) VALUES ('Other site') RETURNING id")
            .fetch_one(&queue.pool)
            .await?;
    sqlx::query(
        "INSERT INTO secret_versions (secret_id, version, state, generation, ciphertext)
         VALUES ('other-ap', 1, 'pending', 1, 'test')",
    )
    .execute(&queue.pool)
    .await?;
    sqlx::query(
        "INSERT INTO devices (id, ip, site_id, vendor, model, role, secret_id, secret_version)
         VALUES (2, '192.0.2.11', ?, 'tachyon', 'TNA-303X', 'ap', 'other-ap', 1)",
    )
    .bind(other_site)
    .execute(&queue.pool)
    .await?;
    sqlx::query(
        "WITH RECURSIVE ids(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM ids WHERE n < ?)
         INSERT INTO queue_jobs (operation_key, site_id, state, created_at, updated_at)
         SELECT 'backup:1:1:' || n, ?, 'failed', 0, 0 FROM ids",
    )
    .bind(MAX_BACKUP_RECORDS - 1)
    .bind(&site)
    .execute(&queue.pool)
    .await?;
    sqlx::query(
        r#"INSERT INTO queue_backup_jobs (job_id, device_id, result)
           SELECT id, 1, '{"state":"failed","code":"read_failed"}' FROM queue_jobs"#,
    )
    .execute(&queue.pool)
    .await?;

    let clock = TestClock(Instant::now());
    let first = LeaseRequest::new("first", clock.at(0), 100)?;
    let old_key = "backup:1:1:abandoned";
    let old = queue
        .claim_backup(1, &site, old_key, &first, || clock.at(0))
        .await?
        .ok_or(TestError::NoReadyClaim)?;
    let second = LeaseRequest::new("second", clock.at(10), 200)?;
    let new_site = other_site.to_string();
    let new_key = "backup:2:1:new";
    let forward_jump = ClockReading {
        utc_ms: 200,
        monotonic: clock.at(99).monotonic,
    };
    assert!(
        queue
            .claim_backup(2, &new_site, new_key, &second, || forward_jump)
            .await?
            .is_none()
    );
    let backward_jump = ClockReading {
        utc_ms: -1000,
        monotonic: clock.at(100).monotonic,
    };
    assert!(
        queue
            .claim_backup(2, &new_site, new_key, &second, || backward_jump)
            .await?
            .is_some()
    );
    assert!(matches!(
        queue.lease_deadline(&site, old.generation()).await,
        Err(QueueError::MissingDeadline)
    ));
    assert!(matches!(
        queue
            .backup_status("backup:1:1:1", || clock.at(100))
            .await?,
        BackupStatus::Finished(_)
    ));
    let records: i64 = sqlx::query_scalar("SELECT count(*) FROM queue_backup_jobs")
        .fetch_one(&queue.pool)
        .await?;
    assert_eq!(records, MAX_BACKUP_RECORDS);
    Ok(())
}

async fn add_config_job(
    pool: &SqlitePool,
    site_id: &str,
    operation_key: &str,
    armed: bool,
    cancelled_at: Option<i64>,
    stage_state: &str,
) -> sqlx::Result<i64> {
    let job_id: i64 = sqlx::query_scalar(
        "INSERT INTO queue_jobs (operation_key, site_id, state, created_at, updated_at)
         VALUES (?, ?, 'queued', 1, 1) RETURNING id",
    )
    .bind(operation_key)
    .bind(site_id)
    .fetch_one(pool)
    .await?;
    // Mirror scheduler admission: a 32-byte intent digest,
    // claim_window_ordinal = 1, and a runnable stage row.
    sqlx::query(
        "INSERT INTO config_job_admission
         (job_id, actor_id, actor, request_id, intent_digest, intent_json, target_ids, cancelled_at, claim_window_ordinal)
         VALUES (?, 1, 'operator', ?, X'000102030405060708090A0B0C0D0E0F101112131415161718191A1B1C1D1E1F', '{}', '[1]', ?, 1)",
    )
    .bind(job_id)
    .bind(format!("request-{operation_key}"))
    .bind(cancelled_at)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO config_job_stages (job_id, state, stage_targets_json, updated_at)
         VALUES (?, ?, '[1]', 1)",
    )
    .bind(job_id)
    .bind(stage_state)
    .execute(pool)
    .await?;
    if armed {
        sqlx::query(
            "INSERT INTO users (id, username, password_hash, role)
             VALUES (1, 'operator', 'x', 'admin')",
        )
        .execute(pool)
        .await?;
        sqlx::query(
            "INSERT INTO hardware_keys (id, user_id, credential_id, public_key_sec1, label)
             VALUES (1, 1, X'01', X'01', 'test')",
        )
        .execute(pool)
        .await?;
        sqlx::query(
            "INSERT INTO armed_grants (plan_digest, window_key, key_id, user_id, sign_count, armed_at, expires_at)
             VALUES ('000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f', '2026-12-12', 1, 1, 1, unixepoch(), unixepoch() + 3600)",
        )
        .execute(pool)
        .await?;
    }
    Ok(job_id)
}

#[tokio::test]
async fn poll_and_backup_yield_to_armed_queued_config_job_when_global_stop_inactive()
-> Result<(), TestError> {
    let (_directory, queue) = setup().await?;
    let site = add_poll_device(&queue.pool).await?.to_string();
    add_config_job(
        &queue.pool,
        &site,
        "config:yield-armed",
        true,
        None,
        "ap_pending",
    )
    .await?;
    let clock = TestClock(Instant::now());
    let request = LeaseRequest::new("poller", clock.at(100), 400)?;
    assert!(matches!(
        queue
            .try_claim_poll(1, 0, &site, &request, || clock.at(100))
            .await?,
        poll::PollClaim::SiteBusy
    ));
    let backup_request = LeaseRequest::new("backupper", clock.at(100), 400)?;
    assert!(
        queue
            .claim_backup(1, &site, "backup:1:1:yield-check", &backup_request, || {
                clock.at(100)
            })
            .await?
            .is_none()
    );
    let leases: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM queue_site_leases WHERE site_id = ? AND job_id IS NOT NULL",
    )
    .bind(&site)
    .fetch_one(&queue.pool)
    .await?;
    assert_eq!(leases, 0);
    Ok(())
}

#[tokio::test]
async fn poll_does_not_yield_to_armed_queued_config_job_when_global_stop_active()
-> Result<(), TestError> {
    let (_directory, queue) = setup().await?;
    let site = add_poll_device(&queue.pool).await?.to_string();
    add_config_job(
        &queue.pool,
        &site,
        "config:stop-active",
        true,
        None,
        "ap_pending",
    )
    .await?;
    sqlx::query(
        "UPDATE config_stop SET actor = 'test', reason = 'stop', stopped_at = 100
         WHERE singleton = 1",
    )
    .execute(&queue.pool)
    .await?;
    let clock = TestClock(Instant::now());
    let request = LeaseRequest::new("poller", clock.at(100), 400)?;
    assert!(matches!(
        queue
            .try_claim_poll(1, 0, &site, &request, || clock.at(100))
            .await?,
        poll::PollClaim::Ready(_)
    ));
    Ok(())
}

#[tokio::test]
async fn poll_does_not_yield_to_unarmed_or_cancelled_queued_config_job() -> Result<(), TestError> {
    let (_directory, queue) = setup().await?;
    let site = add_poll_device(&queue.pool).await?.to_string();
    add_config_job(
        &queue.pool,
        &site,
        "config:unarmed",
        false,
        None,
        "ap_pending",
    )
    .await?;
    let clock = TestClock(Instant::now());
    let request = LeaseRequest::new("poller", clock.at(100), 400)?;
    assert!(matches!(
        queue
            .try_claim_poll(1, 0, &site, &request, || clock.at(100))
            .await?,
        poll::PollClaim::Ready(_)
    ));

    let (_directory, queue) = setup().await?;
    let site = add_poll_device(&queue.pool).await?.to_string();
    add_config_job(
        &queue.pool,
        &site,
        "config:cancelled",
        true,
        Some(1),
        "ap_pending",
    )
    .await?;
    let request = LeaseRequest::new("poller", clock.at(100), 400)?;
    assert!(matches!(
        queue
            .try_claim_poll(1, 0, &site, &request, || clock.at(100))
            .await?,
        poll::PollClaim::Ready(_)
    ));
    Ok(())
}

#[tokio::test]
async fn armed_config_job_on_other_site_does_not_block_poll() -> Result<(), TestError> {
    let (_directory, queue) = setup().await?;
    let site = add_poll_device(&queue.pool).await?.to_string();
    let other_site: i64 =
        sqlx::query_scalar("INSERT INTO sites (name) VALUES ('Other site') RETURNING id")
            .fetch_one(&queue.pool)
            .await?;
    add_config_job(
        &queue.pool,
        &other_site.to_string(),
        "config:other-site",
        true,
        None,
        "ap_pending",
    )
    .await?;
    let clock = TestClock(Instant::now());
    let request = LeaseRequest::new("poller", clock.at(100), 400)?;
    assert!(matches!(
        queue
            .try_claim_poll(1, 0, &site, &request, || clock.at(100))
            .await?,
        poll::PollClaim::Ready(_)
    ));
    Ok(())
}

async fn poll_claim_is_ready(queue: &Queue<TestAudit>, site: &str) -> Result<bool, TestError> {
    let clock = TestClock(Instant::now());
    let request = LeaseRequest::new("poller", clock.at(100), 400)?;
    Ok(matches!(
        queue
            .try_claim_poll(1, 0, site, &request, || clock.at(100))
            .await?,
        poll::PollClaim::Ready(_)
    ))
}

#[tokio::test]
async fn poll_does_not_yield_when_armed_job_stage_is_held_or_complete() -> Result<(), TestError> {
    for stage_state in ["held", "complete"] {
        let (_directory, queue) = setup().await?;
        let site = add_poll_device(&queue.pool).await?.to_string();
        add_config_job(
            &queue.pool,
            &site,
            &format!("config:stage-{stage_state}"),
            true,
            None,
            stage_state,
        )
        .await?;
        assert!(
            poll_claim_is_ready(&queue, &site).await?,
            "poll yielded for stage {stage_state}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn poll_does_not_yield_when_armed_grant_is_expired() -> Result<(), TestError> {
    let (_directory, queue) = setup().await?;
    let site = add_poll_device(&queue.pool).await?.to_string();
    add_config_job(
        &queue.pool,
        &site,
        "config:expired-grant",
        true,
        None,
        "ap_pending",
    )
    .await?;
    sqlx::query("UPDATE armed_grants SET expires_at = unixepoch()")
        .execute(&queue.pool)
        .await?;
    assert!(poll_claim_is_ready(&queue, &site).await?);
    Ok(())
}

#[tokio::test]
async fn poll_does_not_yield_when_armed_grant_is_revoked() -> Result<(), TestError> {
    let (_directory, queue) = setup().await?;
    let site = add_poll_device(&queue.pool).await?.to_string();
    add_config_job(
        &queue.pool,
        &site,
        "config:revoked-grant",
        true,
        None,
        "ap_pending",
    )
    .await?;
    sqlx::query("UPDATE armed_grants SET revoked_at = unixepoch()")
        .execute(&queue.pool)
        .await?;
    assert!(poll_claim_is_ready(&queue, &site).await?);
    Ok(())
}

#[tokio::test]
async fn poll_does_not_yield_when_hardware_key_is_revoked() -> Result<(), TestError> {
    let (_directory, queue) = setup().await?;
    let site = add_poll_device(&queue.pool).await?.to_string();
    add_config_job(
        &queue.pool,
        &site,
        "config:revoked-key",
        true,
        None,
        "ap_pending",
    )
    .await?;
    sqlx::query("UPDATE hardware_keys SET revoked_at = unixepoch() WHERE id = 1")
        .execute(&queue.pool)
        .await?;
    assert!(poll_claim_is_ready(&queue, &site).await?);
    Ok(())
}

#[tokio::test]
async fn poll_does_not_yield_when_armed_user_is_disabled() -> Result<(), TestError> {
    let (_directory, queue) = setup().await?;
    let site = add_poll_device(&queue.pool).await?.to_string();
    add_config_job(
        &queue.pool,
        &site,
        "config:disabled-user",
        true,
        None,
        "ap_pending",
    )
    .await?;
    sqlx::query("UPDATE users SET enabled = 0 WHERE id = 1")
        .execute(&queue.pool)
        .await?;
    assert!(poll_claim_is_ready(&queue, &site).await?);
    Ok(())
}

#[tokio::test]
async fn poll_and_backup_yield_to_an_armed_firmware_rollout() -> Result<(), TestError> {
    let (_directory, queue) = setup().await?;
    let site = add_poll_device(&queue.pool).await?.to_string();
    sqlx::raw_sql(
        "INSERT INTO users(id,username,password_hash,role) VALUES (1,'admin','x','admin');
         INSERT INTO hardware_keys(id,user_id,credential_id,public_key_sec1,label)
             VALUES (1,1,X'01',X'01','test');
         INSERT INTO firmware_rollouts(id,status,window_key,cutoff_utc_ms,ramp_ordinal,job_id,plan_digest)
             VALUES (1,'queued','w',(unixepoch()+60)*1000,1,'fw-1',printf('%064d',0));
         INSERT INTO armed_grants(plan_digest,window_key,key_id,user_id,sign_count,armed_at,expires_at)
             SELECT plan_digest,window_key,1,1,1,unixepoch(),unixepoch()+60 FROM firmware_rollouts;
         INSERT INTO firmware_rollout_devices
             (rollout_id,position,device_id,site_id,kind,family,vendor,model,artifact_sha256,target_version)
             SELECT 1,0,id,site_id,'ap','test',vendor,model,'test','2' FROM devices WHERE id=1;",
    ).execute(&queue.pool).await?;

    assert!(!poll_claim_is_ready(&queue, &site).await?);
    let clock = TestClock(Instant::now());
    let request = LeaseRequest::new("backup", clock.at(100), 400)?;
    assert!(
        queue
            .claim_backup(1, &site, "backup:1:0:daily-1", &request, || clock.at(100))
            .await?
            .is_none()
    );

    sqlx::query("UPDATE armed_grants SET revoked_at=unixepoch()")
        .execute(&queue.pool)
        .await?;
    assert!(poll_claim_is_ready(&queue, &site).await?);
    Ok(())
}

#[tokio::test]
async fn cancelled_firmware_keeps_moved_device_blocked_until_readback() -> Result<(), TestError> {
    use crate::firmware::leases::{Cleanup, Reservation, SiteLease};
    let (_directory, queue) = setup().await?;
    let site = add_poll_device(&queue.pool).await?.to_string();
    let clock = TestClock(Instant::now());
    let request = LeaseRequest::new("poller", clock.at(100), 400)?;
    let cleanup = Cleanup::default();
    sqlx::query("INSERT INTO firmware_artifacts(sha256,filename,size) VALUES (?, 'test.bin', 1)")
        .bind("a".repeat(64))
        .execute(&queue.pool)
        .await?;
    for id in [1, 2] {
        let mut tx = queue.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("INSERT INTO firmware_attempts(id,device_id,artifact_sha256,model,starting_version,target_version,state)
                     VALUES (?,1,?,'TNA-303X','1','2','activating')")
            .bind(id).bind("a".repeat(64)).execute(&mut *tx).await?;
        let Reservation::Reserved(lease) =
            SiteLease::reserve(&mut tx, &queue.pool, &cleanup, 1, id).await?
        else {
            return Err(TestError::NoReadyClaim);
        };
        tx.commit().await?;
        assert!(
            queue
                .claim_poll(1, 0, &site, &request, || clock.at(100))
                .await?
                .is_none()
        );
        assert!(
            queue
                .claim_backup(1, &site, "backup:1:0:daily-1", &request, || clock.at(100))
                .await?
                .is_none()
        );
        if id == 1 {
            sqlx::query("UPDATE firmware_attempts SET state='succeeded' WHERE id=1")
                .execute(&queue.pool)
                .await?;
            lease.release(true).await?;
        } else {
            sqlx::raw_sql(
                "INSERT INTO sites(id,name) VALUES(2,'Moved');
                UPDATE devices SET site_id=2,poll_revision=1 WHERE id=1;",
            )
            .execute(&queue.pool)
            .await?;
            assert!(
                queue
                    .claim_poll(1, 1, "2", &request, || clock.at(100))
                    .await?
                    .is_none()
            );
            drop(lease);
            cleanup.drain().await;
            let outcome: String = sqlx::query_scalar(
                "SELECT outcome FROM firmware_attempts WHERE id=2 AND state='failed'",
            )
            .fetch_one(&queue.pool)
            .await?;
            assert_eq!(outcome, "interrupted_by_cancellation");
            assert!(
                queue
                    .claim_poll(1, 1, "2", &request, || clock.at(100))
                    .await?
                    .is_none()
            );
            let recovery = crate::firmware::leases::Recovery::pending(&queue.pool, id)
                .await?
                .ok_or(TestError::NoRecoveryClaim)?;
            assert!(
                recovery
                    .confirm(
                        &queue.pool,
                        &crate::auth::Admin::for_test(),
                        "TNA-303X",
                        "2",
                        "2"
                    )
                    .await?
            );
        }
    }
    assert!(
        queue
            .claim_poll(1, 1, "2", &request, || clock.at(100))
            .await?
            .is_some()
    );
    let mut tx = queue.pool.begin_with("BEGIN IMMEDIATE").await?;
    assert!(matches!(
        SiteLease::reserve(&mut tx, &queue.pool, &cleanup, 1, 3).await?,
        Reservation::PollOrBackupBusy
    ));
    Ok(())
}

#[tokio::test]
async fn restart_blocks_polls_and_backups_until_firmware_readback() -> Result<(), TestError> {
    use crate::firmware::leases::{Recovery, reconcile};
    let (_directory, queue) = setup().await?;
    let pool = &queue.pool;
    let site = add_poll_device(pool).await?.to_string();
    sqlx::query("INSERT INTO firmware_artifacts(sha256,filename,size) VALUES (?, 'test.bin',1)")
        .bind("a".repeat(64))
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO firmware_attempts(id,device_id,artifact_sha256,model,starting_version,target_version,state)
                 VALUES (1,1,?,'TNA-303X','1','2','rebooting')")
        .bind("a".repeat(64)).execute(pool).await?;
    sqlx::raw_sql(
        "INSERT INTO queue_jobs VALUES (1,'firmware-attempt-1-token','1','claimed',0,0),
                                        (2,'firmware-attempt-10-orphan','2','claimed',0,0);
         INSERT INTO queue_site_leases VALUES ('1',1,'firmware-attempt-1-token',1,1),
                                             ('2',2,'firmware-attempt-10-orphan',1,1);",
    )
    .execute(pool)
    .await?;
    let clock = TestClock(Instant::now());
    let request = LeaseRequest::new("poller", clock.at(100), 400)?;
    let admin = crate::auth::Admin::for_test();
    for _ in 0..2 {
        reconcile(pool).await?;
        let orphan_released: bool = sqlx::query_scalar(
            "SELECT l.job_id IS NULL AND j.state='failed' FROM queue_site_leases l
             JOIN queue_jobs j ON j.site_id=l.site_id WHERE l.site_id='2'",
        )
        .fetch_one(pool)
        .await?;
        assert!(orphan_released);
        let pending = Recovery::pending(pool, 1)
            .await?
            .ok_or(TestError::NoRecoveryClaim)?;
        assert!(!pending.confirm(pool, &admin, "TNA-303X", "1", "2").await?);
        assert!(
            queue
                .claim_poll(1, 0, &site, &request, || clock.at(100))
                .await?
                .is_none()
        );
        assert!(
            queue
                .claim_backup(1, &site, "backup:1:0:daily-1", &request, || clock.at(100))
                .await?
                .is_none()
        );
    }
    let pending = Recovery::pending(pool, 1)
        .await?
        .ok_or(TestError::NoRecoveryClaim)?;
    let stale = Recovery::pending(pool, 1)
        .await?
        .ok_or(TestError::NoRecoveryClaim)?;
    assert!(pending.confirm(pool, &admin, "TNA-303X", "2", "2").await?);
    reconcile(pool).await?;
    assert!(Recovery::pending(pool, 1).await?.is_none());
    let lease = queue
        .claim_poll(1, 0, &site, &request, || clock.at(100))
        .await?
        .ok_or(TestError::NoReadyClaim)?;
    assert!(!stale.confirm(pool, &admin, "TNA-303X", "2", "2").await?);
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    assert!(
        queue
            .finish_poll(&mut tx, &lease, 1, true, || clock.at(110))
            .await?
            .is_some()
    );
    tx.commit().await?;
    queue.forget_poll(&lease).await;
    assert!(
        queue
            .claim_backup(1, &site, "backup:1:0:daily-1", &request, || clock.at(120))
            .await?
            .is_some()
    );
    Ok(())
}

#[tokio::test]
async fn restart_recovers_firmware_without_a_site_lease() -> Result<(), TestError> {
    assert_leaseless_firmware_recovery(false).await
}

#[tokio::test]
async fn restart_recovers_firmware_when_another_job_owns_the_site() -> Result<(), TestError> {
    assert_leaseless_firmware_recovery(true).await
}

async fn assert_leaseless_firmware_recovery(occupied: bool) -> Result<(), TestError> {
    use crate::firmware::leases::{Recovery, reconcile};

    let (_directory, queue) = setup().await?;
    let pool = &queue.pool;
    let site = add_poll_device(pool).await?.to_string();
    sqlx::raw_sql(
        "INSERT INTO firmware_artifacts(sha256,filename,size) VALUES (hex(zeroblob(32)), 'test.bin',1);
         INSERT INTO firmware_attempts(id,device_id,artifact_sha256,model,starting_version,target_version,state)
         VALUES (1,1,hex(zeroblob(32)),'TNA-303X','1','2','rebooting');",
    )
    .execute(pool)
    .await?;
    if occupied {
        sqlx::raw_sql(
            "INSERT INTO queue_jobs VALUES (1,'other-job','1','claimed',0,0);
             INSERT INTO queue_site_leases VALUES ('1',1,'other-worker',9223372036854775807,1);",
        )
        .execute(pool)
        .await?;
    }
    reconcile(pool).await?;
    let admin = crate::auth::Admin::for_test();
    let pending = Recovery::pending(pool, 1)
        .await?
        .ok_or(TestError::NoRecoveryClaim)?;
    assert!(!pending.confirm(pool, &admin, "TNA-303X", "1", "2").await?);
    let (probe_site, revision) = if occupied {
        sqlx::raw_sql(
            "INSERT INTO sites(id,name) VALUES(2,'Moved');
             UPDATE devices SET site_id=2,poll_revision=1 WHERE id=1;",
        )
        .execute(pool)
        .await?;
        ("2", 1)
    } else {
        (site.as_str(), 0)
    };
    let clock = TestClock(Instant::now());
    let request = LeaseRequest::new("poller", clock.at(100), 400)?;
    assert!(
        queue
            .claim_poll(1, revision, probe_site, &request, || clock.at(100))
            .await?
            .is_none()
    );
    assert!(
        queue
            .claim_backup(1, probe_site, "backup:1:0:daily-1", &request, || clock
                .at(100))
            .await?
            .is_none()
    );
    let revision = if occupied {
        sqlx::query("UPDATE devices SET site_id=1,poll_revision=2 WHERE id=1")
            .execute(pool)
            .await?;
        2
    } else {
        revision
    };
    let pending = Recovery::pending(pool, 1)
        .await?
        .ok_or(TestError::NoRecoveryClaim)?;
    assert!(pending.confirm(pool, &admin, "TNA-303X", "2", "2").await?);
    assert!(Recovery::pending(pool, 1).await?.is_none());
    if occupied {
        let owner: String =
            sqlx::query_scalar("SELECT owner FROM queue_site_leases WHERE site_id='1'")
                .fetch_one(pool)
                .await?;
        assert_eq!(owner, "other-worker");
        sqlx::raw_sql(
            "UPDATE queue_jobs SET state='done' WHERE id=1;
             UPDATE queue_site_leases SET owner=NULL,job_id=NULL,expires_at=NULL WHERE site_id='1';",
        )
        .execute(pool)
        .await?;
    }
    assert!(
        queue
            .claim_poll(1, revision, &site, &request, || clock.at(100))
            .await?
            .is_some()
    );
    Ok(())
}

#[tokio::test]
async fn restart_preserves_completed_legacy_firmware_recovery() -> Result<(), TestError> {
    use crate::firmware::leases::{Recovery, reconcile};

    let (_directory, queue) = setup().await?;
    let pool = &queue.pool;
    let site = add_poll_device(pool).await?.to_string();
    sqlx::raw_sql(
        "INSERT INTO firmware_artifacts(sha256,filename,size) VALUES (hex(zeroblob(32)), 'test.bin',1);
         INSERT INTO firmware_attempts
           (id,device_id,artifact_sha256,model,starting_version,target_version,state,outcome)
         VALUES (1,1,hex(zeroblob(32)),'TNA-303X','1','2','failed','interrupted_by_restart'),
                (2,1,hex(zeroblob(32)),'TNA-303X','1','2','failed','interrupted_by_cancellation');
         INSERT INTO audit_events(actor,request_id,action,target,detail_json)
         VALUES ('admin','readback','firmware.attempt.recovery_verified','1','{}'),
                ('system','firmware-attempt-2','firmware.attempt.interrupted_by_cancellation','2',
                 json_object('phase','eligible','readback_required',0));",
    )
    .execute(pool)
    .await?;
    reconcile(pool).await?;
    assert!(Recovery::pending(pool, 1).await?.is_none());
    assert!(Recovery::pending(pool, 2).await?.is_none());
    let clock = TestClock(Instant::now());
    let request = LeaseRequest::new("poller", clock.at(100), 400)?;
    assert!(
        queue
            .claim_poll(1, 0, &site, &request, || clock.at(100))
            .await?
            .is_some()
    );
    Ok(())
}
