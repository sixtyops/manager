use std::path::Path;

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

async fn connect(path: &Path) -> Result<Queue<TestAudit>, QueueError> {
    Queue::connect(
        SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true),
        TestAudit,
    )
    .await
}

async fn setup() -> Result<(tempfile::TempDir, Queue<TestAudit>), TestError> {
    let directory = tempfile::tempdir()?;
    let queue = connect(&directory.path().join("manager.db")).await?;
    sqlx::migrate!().run(&queue.pool).await?;
    sqlx::query(
        "CREATE TABLE test_audit (
            site_id TEXT NOT NULL, generation INTEGER NOT NULL,
            job_id INTEGER NOT NULL, claimed_at INTEGER NOT NULL,
            PRIMARY KEY (site_id, generation)
        )",
    )
    .execute(&queue.pool)
    .await?;
    Ok((directory, queue))
}

fn ready(claim: Option<Claim>) -> Result<Lease, TestError> {
    match claim {
        Some(Claim::Ready(lease)) => Ok(lease),
        _ => Err(TestError::NoReadyClaim),
    }
}

#[tokio::test]
async fn racing_workers_share_one_job_and_one_lease_across_restart() -> Result<(), TestError> {
    let (directory, first) = setup().await?;
    let path = directory.path().join("manager.db");
    let second = connect(&path).await?;
    let (a, b) = tokio::join!(
        first.enqueue("poll:ap-1:cycle-9", "site-1", 50),
        second.enqueue("poll:ap-1:cycle-9", "site-1", 50)
    );
    let job_id = a?;
    assert_eq!(job_id, b?);
    let (a, b) = tokio::join!(
        first.claim("site-1", "worker-a", 100, 200),
        second.claim("site-1", "worker-b", 100, 200)
    );
    let (a, b) = (a?, b?);
    assert_ne!(a.is_some(), b.is_some());
    let mut old = ready(a.or(b))?;
    assert_eq!(old.job_id(), job_id);
    assert_eq!(old.generation(), 1);
    assert_eq!(old.expires_at(), 200);
    first.pool.close().await;
    second.pool.close().await;

    let restarted = connect(&path).await?;
    assert_eq!(restarted.job_id("poll:ap-1:cycle-9").await?, Some(job_id));
    assert_eq!(
        restarted
            .enqueue("poll:ap-1:cycle-9", "site-1", 198)
            .await?,
        job_id
    );
    assert!(
        restarted
            .claim("site-1", "worker-c", 199, 300)
            .await?
            .is_none()
    );
    let current = ready(restarted.claim("site-1", "worker-c", 200, 300).await?)?;
    assert_eq!(current.job_id(), job_id);
    assert_eq!(current.generation(), 2);

    old.owner.clone_from(&current.owner);
    assert!(matches!(
        restarted.transition(&old, 201, Transition::Complete).await,
        Err(QueueError::TransitionRejected)
    ));
    let stored = ready(restarted.current_claim("site-1", "worker-c", 201).await?)?;
    assert_eq!(stored.generation(), current.generation());
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM test_audit")
        .fetch_one(&restarted.pool)
        .await?;
    assert_eq!(count, 2);
    Ok(())
}

#[tokio::test]
async fn expired_dispatch_requires_readback_before_another_dispatch() -> Result<(), TestError> {
    let (directory, queue) = setup().await?;
    let job_id = queue.enqueue("change-ap", "site-1", 90).await?;
    let next_id = queue.enqueue("change-cpe", "site-1", 91).await?;
    let lease = ready(queue.claim("site-1", "worker-a", 100, 200).await?)?;
    queue
        .transition(&lease, 101, Transition::RecordDispatch)
        .await?;
    assert!(matches!(
        queue.current_claim("site-1", "worker-a", 102).await?,
        Some(Claim::DispatchRecorded(_))
    ));
    assert!(matches!(
        queue.transition(&lease, 200, Transition::Complete).await,
        Err(QueueError::TransitionRejected)
    ));
    queue.pool.close().await;
    let restarted = connect(&directory.path().join("manager.db")).await?;

    let Some(Claim::Recover(recovery)) = restarted.claim("site-1", "worker-b", 200, 300).await?
    else {
        return Err(TestError::NoRecoveryClaim);
    };
    assert_eq!(recovery.job_id(), job_id);
    assert_eq!(recovery.generation(), lease.generation() + 1);
    assert!(matches!(
        restarted
            .transition(&recovery, 201, Transition::RecordDispatch)
            .await,
        Err(QueueError::TransitionRejected)
    ));
    assert!(matches!(
        restarted
            .transition(&recovery, 201, Transition::Requeue)
            .await,
        Err(QueueError::TransitionRejected)
    ));
    restarted
        .transition(&recovery, 202, Transition::ConfirmNoEffect)
        .await?;
    restarted
        .transition(&recovery, 203, Transition::RecordDispatch)
        .await?;
    restarted
        .transition(&recovery, 204, Transition::Complete)
        .await?;

    let next = ready(restarted.claim("site-1", "worker-c", 205, 300).await?)?;
    assert_eq!(next.job_id(), next_id);
    assert_eq!(next.generation(), 3);
    assert_eq!(restarted.enqueue("change-ap", "site-1", 206).await?, job_id);
    Ok(())
}

#[tokio::test]
async fn site_leases_are_independent_and_requeue_releases_ownership() -> Result<(), TestError> {
    let (_directory, queue) = setup().await?;
    queue.enqueue("poll-a", "site-a", 100).await?;
    queue.enqueue("poll-b", "site-b", 100).await?;
    let a = ready(queue.claim("site-a", "worker-a", 101, 200).await?)?;
    let b = ready(queue.claim("site-b", "worker-b", 102, 200).await?)?;
    assert_eq!(b.generation(), 1);
    queue.transition(&a, 103, Transition::Requeue).await?;
    assert!(
        queue
            .current_claim("site-a", "worker-a", 104)
            .await?
            .is_none()
    );
    let next = ready(queue.claim("site-a", "worker-c", 104, 200).await?)?;
    assert_eq!(next.job_id(), a.job_id());
    assert_eq!(next.generation(), 2);
    assert!(
        queue
            .current_claim("site-b", "worker-b", 104)
            .await?
            .is_some()
    );
    Ok(())
}

#[tokio::test]
async fn failed_audit_leaves_no_lease_or_generation() -> Result<(), TestError> {
    let (_directory, queue) = setup().await?;
    let job_id = queue.enqueue("poll-a", "site-a", 100).await?;
    sqlx::query(
        "CREATE TRIGGER refuse_claim BEFORE INSERT ON test_audit
         BEGIN SELECT RAISE(ABORT, 'test audit failure'); END",
    )
    .execute(&queue.pool)
    .await?;
    assert!(matches!(
        queue.claim("site-a", "worker-a", 101, 200).await,
        Err(QueueError::Storage(_))
    ));
    assert!(
        queue
            .current_claim("site-a", "worker-a", 102)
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
    let lease = ready(queue.claim("site-a", "worker-b", 103, 200).await?)?;
    assert_eq!(lease.generation(), 1);
    Ok(())
}

#[tokio::test]
async fn concurrent_admission_respects_capacity_and_duplicates_still_resolve()
-> Result<(), TestError> {
    let (_directory, queue) = setup().await?;
    sqlx::query(
        "WITH RECURSIVE seed(n) AS (
             VALUES(1) UNION ALL SELECT n + 1 FROM seed WHERE n < ?
         )
         INSERT INTO queue_jobs (operation_key, site_id, state, created_at, updated_at)
         SELECT 'seed-' || n, 'site-a', 'queued', 100, 100 FROM seed",
    )
    .bind(MAX_PENDING_JOBS - 1)
    .execute(&queue.pool)
    .await?;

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
