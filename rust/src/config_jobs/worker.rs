#![cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "The production executor is deferred to the follow-up slice"
    )
)]

use crate::{
    auth::standards::drift::Plan,
    config_jobs::{
        health::{GateConfig, GateInput},
        runner::{self, RunWindowChecks, RunnerOutcome, StageExecutor},
        scheduler,
    },
    queue::{ClaimAudit, ClockReading, LeaseRequest, Queue, windows::WindowSettings},
};
use sqlx::SqlitePool;

/// The mounted, bounded scheduled config worker.
pub(crate) struct Worker<'a> {
    executor: Option<&'a dyn StageExecutor>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("The configuration worker has no executor.")]
    MissingExecutor,
    #[error(transparent)]
    Runner(#[from] runner::Error),
}

impl Worker<'_> {
    /// Construct the production worker. No production stage executor is installed yet.
    pub(crate) const fn production() -> Self {
        Self { executor: None }
    }

    #[cfg(test)]
    pub(crate) const fn with_test_executor(executor: &dyn StageExecutor) -> Worker<'_> {
        Worker {
            executor: Some(executor),
        }
    }

    pub(crate) const fn is_available(&self) -> bool {
        self.executor.is_some()
    }

    pub(crate) async fn admit_safe_plan(
        &self,
        pool: &SqlitePool,
        site_id: &str,
        plan: &Plan,
        now_ms: i64,
    ) -> Result<i64, scheduler::Error> {
        scheduler::admit_safe_plan(pool, site_id, plan, now_ms).await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Keep the mounted worker boundary explicit"
    )]
    pub(crate) async fn run_window<A: ClaimAudit>(
        &self,
        pool: &SqlitePool,
        queue: &Queue<A>,
        checks: &dyn RunWindowChecks,
        config: &GateConfig,
        job_id: i64,
        site_id: &str,
        lease_request: &LeaseRequest<'_>,
        clock: impl Fn() -> ClockReading,
        settings: &WindowSettings<'_>,
        targets: &[i64],
        preflight: GateInput,
        postflight: GateInput,
    ) -> Result<Option<RunnerOutcome>, Error> {
        let executor = self.executor.ok_or(Error::MissingExecutor)?;
        runner::run_window(
            pool,
            queue,
            executor,
            checks,
            config,
            job_id,
            site_id,
            lease_request,
            clock,
            settings,
            targets,
            preflight,
            postflight,
        )
        .await
        .map_err(Error::from)
    }
}
