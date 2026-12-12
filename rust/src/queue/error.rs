use std::io;

use super::windows::WindowError;

#[derive(Debug, thiserror::Error)]
pub enum QueueError {
    #[error("The data directory already has an open queue")]
    AlreadyOpen,
    #[error("Cannot lock the queue data directory")]
    DataDirectoryLock(#[source] io::Error),
    #[error("The active lease has no monotonic deadline")]
    MissingDeadline,
    #[error("Queue has reached its queued job limit")]
    Full,
    #[error("Configuration writes require admission")]
    AdmissionRequired,
    #[error("Configuration write requires an active hardware-armed grant for this plan and window")]
    HardwareArmingRequired,
    #[error("Lease requires an owner and a valid expiry in the future")]
    InvalidLease,
    #[error("Lease is stale or the job state rejects this transition")]
    TransitionRejected,
    #[error(transparent)]
    Window(#[from] WindowError),
    #[error("Queue database operation failed")]
    Storage(#[from] sqlx::Error),
    #[error("Queue commit failed. Read back state before retrying")]
    Commit(#[source] sqlx::Error),
}
