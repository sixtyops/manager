use sqlx::SqliteConnection;

use super::{ClaimAudit, ClockReading, LeaseRequest, Queue, QueueError};

impl<A: ClaimAudit> Queue<A> {
    pub(super) async fn available_site(
        &self,
        conn: &mut SqliteConnection,
        site_id: &str,
        request: &LeaseRequest<'_>,
        now: ClockReading,
    ) -> Result<Option<Option<i64>>, QueueError> {
        if now.monotonic >= request.deadline {
            return Err(QueueError::InvalidLease);
        }
        let current: Option<(i64, bool)> = sqlx::query_as(
            "SELECT generation, owner GLOB 'firmware-attempt-*' FROM queue_site_leases
             WHERE site_id = ? AND job_id IS NOT NULL",
        )
        .bind(site_id)
        .fetch_optional(conn)
        .await?;
        // Firmware holds the site through readback, independent of the wall clock.
        let current = match current {
            Some((_, true)) => return Ok(None),
            Some((generation, false)) => Some(generation),
            None => None,
        };
        if let Some(generation) = current
            && now.monotonic < self.lease_deadline(site_id, generation).await?
        {
            return Ok(None);
        }
        Ok(Some(current))
    }
}
