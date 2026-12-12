use std::{path::Path, time::Duration};

use jiff::Timestamp;
use tokio::time::{Instant, sleep};

use super::super::attempt::Attempt;
use super::{
    Dispatch, RECONNECT_TIMEOUT,
    activate::{ActivateDispatch, ActivateError, RunningVersion},
    stage::{DispatchReply, StageDispatch, StageError, StagingState},
    stopped,
};

impl StageDispatch for Dispatch {
    async fn dispatch_stage(
        &self,
        _attempt: &Attempt,
        artifact: &Path,
    ) -> Result<DispatchReply, StageError> {
        if stopped(&self.database)
            .await
            .map_err(|_| StageError::Dispatch)?
        {
            return Err(StageError::Dispatch);
        }
        let (session, _) = self
            .context
            .connect()
            .await
            .map_err(|_| StageError::Dispatch)?;
        match session.stage(artifact, &self.filename).await {
            Ok(()) => Ok(DispatchReply::Accepted),
            Err(_) => Ok(DispatchReply::LostReply),
        }
    }
    async fn read_staging(&self, attempt: &Attempt) -> Result<StagingState, StageError> {
        let Ok((session, _)) = self.context.connect().await else {
            return Ok(StagingState::Unreadable);
        };
        let Ok(banks) = session.bootbank().await else {
            return Ok(StagingState::Unreadable);
        };
        Ok(
            if banks.active.firmux == attempt.target_version
                || banks.backup.firmux == attempt.target_version
            {
                StagingState::Staged
            } else {
                StagingState::NotStaged
            },
        )
    }
}

impl ActivateDispatch for Dispatch {
    async fn dispatch_activation(&self, attempt: &Attempt) -> Result<DispatchReply, ActivateError> {
        if stopped(&self.database)
            .await
            .map_err(|_| ActivateError::Dispatch)?
        {
            return Err(ActivateError::Held);
        }
        let (session, _) = self
            .context
            .connect()
            .await
            .map_err(|_| ActivateError::Dispatch)?;
        let _ = attempt;
        match session.activate().await {
            Ok(()) => Ok(DispatchReply::Accepted),
            Err(_) => Ok(DispatchReply::LostReply),
        }
    }
    async fn dispatch_reboot(&self, _attempt: &Attempt) -> Result<DispatchReply, ActivateError> {
        if stopped(&self.database)
            .await
            .map_err(|_| ActivateError::Dispatch)?
        {
            return Err(ActivateError::Held);
        }
        let (session, _) = self
            .context
            .connect()
            .await
            .map_err(|_| ActivateError::Dispatch)?;
        match session.reboot().await {
            Ok(()) => Ok(DispatchReply::Accepted),
            Err(_) => Ok(DispatchReply::LostReply),
        }
    }
    async fn read_staging(&self, attempt: &Attempt) -> Result<StagingState, ActivateError> {
        let Ok((session, _)) = self.context.connect().await else {
            return Ok(StagingState::Unreadable);
        };
        let Ok(banks) = session.bootbank().await else {
            return Ok(StagingState::Unreadable);
        };
        Ok(
            if banks.active.firmux == attempt.target_version
                || banks.backup.firmux == attempt.target_version
            {
                StagingState::Staged
            } else {
                StagingState::NotStaged
            },
        )
    }
    async fn wait_reconnect(&self, _attempt: &Attempt) -> Result<(), ActivateError> {
        let deadline = Instant::now() + RECONNECT_TIMEOUT;
        loop {
            if self.context.connect().await.is_ok() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(ActivateError::Held);
            }
            sleep(Duration::from_secs(2)).await;
        }
    }
    async fn read_running_version_fresh(
        &self,
        _attempt: &Attempt,
    ) -> Result<RunningVersion, ActivateError> {
        match self.context.connect().await {
            Ok((_, identity)) => Ok(RunningVersion::Verified {
                model: identity.model,
                version: identity.firmware,
                observed_at: Timestamp::now(),
            }),
            Err(_) => Ok(RunningVersion::Unreadable),
        }
    }
}
