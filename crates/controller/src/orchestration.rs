use std::num::NonZeroU16;
use std::time::Duration;

use chrono::Utc;
use tokio::sync::broadcast;

use crate::domain::TaskId;
use crate::operations::EventHub;
use crate::persistence::Store;
use crate::recovery::{Reconciler, RecoveryCommandKind, ShutdownCoordinator, StagePermit};
use crate::scheduler::{Scheduler, TransferExecutor};

mod recovery_scan;

// Poll cadence is independent of remote request timeout policy.
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(1);

const RECOVERY_PAGE_SIZE: NonZeroU16 = match NonZeroU16::new(256) {
    Some(value) => value,
    None => NonZeroU16::MIN,
};

#[derive(Debug, thiserror::Error)]
pub enum OrchestrationError {
    #[error(transparent)]
    Persistence(#[from] crate::persistence::PersistenceError),
    #[error(transparent)]
    Scheduler(#[from] crate::scheduler::SchedulerError),
    #[error(transparent)]
    Recovery(#[from] crate::recovery::RecoveryError),
    #[error(transparent)]
    Transfer(#[from] crate::scheduler::TransferError),
    #[error("an orchestration stage task terminated unexpectedly")]
    StageJoin(#[from] tokio::task::JoinError),
}

pub struct Orchestrator {
    store: Store,
    scheduler: Scheduler,
    reconciler: Reconciler,
    transfers: TransferExecutor,
    shutdown: ShutdownCoordinator,
    wakeups: broadcast::Receiver<()>,
    poll_interval: Duration,
    recovery_page_size: NonZeroU16,
}

impl Orchestrator {
    #[must_use]
    pub fn new(
        store: Store,
        scheduler: Scheduler,
        reconciler: Reconciler,
        transfers: TransferExecutor,
        shutdown: ShutdownCoordinator,
        events: &EventHub,
    ) -> Self {
        Self {
            store,
            scheduler,
            reconciler,
            transfers,
            shutdown,
            wakeups: events.subscribe_wakeups(),
            poll_interval: DEFAULT_POLL_INTERVAL,
            recovery_page_size: RECOVERY_PAGE_SIZE,
        }
    }

    #[must_use]
    pub fn with_recovery_page_size(mut self, page_size: NonZeroU16) -> Self {
        self.recovery_page_size = page_size;
        self
    }
}

struct StageOutcome {
    task_id: TaskId,
    result: Result<bool, StageError>,
}

#[derive(Debug, thiserror::Error)]
enum StageError {
    #[error(transparent)]
    Recovery(#[from] crate::recovery::RecoveryError),
    #[error(transparent)]
    Transfer(#[from] crate::scheduler::TransferError),
}

impl StageError {
    const fn retryable(&self) -> bool {
        match self {
            // A lifecycle CAS miss or mismatched task/attempt snapshot only
            // means another writer, such as an operator's cancel or abandon,
            // moved the task on; the next pass reloads and converges.
            Self::Recovery(
                crate::recovery::RecoveryError::Conflict
                | crate::recovery::RecoveryError::LocalCleanup(_)
                | crate::recovery::RecoveryError::Lifecycle(
                    crate::lifecycle::LifecycleError::Conflict
                    | crate::lifecycle::LifecycleError::AttemptMismatch,
                ),
            )
            | Self::Transfer(
                crate::scheduler::TransferError::Conflict
                | crate::scheduler::TransferError::Busy
                | crate::scheduler::TransferError::RetryNotDue
                | crate::scheduler::TransferError::WorkerRejected(_)
                | crate::scheduler::TransferError::Lifecycle(
                    crate::lifecycle::LifecycleError::Conflict
                    | crate::lifecycle::LifecycleError::AttemptMismatch,
                ),
            ) => true,
            Self::Recovery(crate::recovery::RecoveryError::Remote(error))
            | Self::Transfer(crate::scheduler::TransferError::Remote(error)) => {
                error.is_transient()
            }
            Self::Recovery(
                crate::recovery::RecoveryError::Persistence(_)
                | crate::recovery::RecoveryError::Lifecycle(_)
                | crate::recovery::RecoveryError::ClientConfig(_)
                | crate::recovery::RecoveryError::Worker(_)
                | crate::recovery::RecoveryError::Scheduler(_)
                | crate::recovery::RecoveryError::MissingAttempt
                | crate::recovery::RecoveryError::MissingWorker
                | crate::recovery::RecoveryError::HealthDelayRange
                | crate::recovery::RecoveryError::SubmissionDelayRange,
            )
            | Self::Transfer(
                crate::scheduler::TransferError::MissingEvidence
                | crate::scheduler::TransferError::TimeRange
                | crate::scheduler::TransferError::Jitter(_)
                | crate::scheduler::TransferError::Persistence(_)
                | crate::scheduler::TransferError::Lifecycle(_)
                | crate::scheduler::TransferError::Path(_)
                | crate::scheduler::TransferError::ClientConfig(_)
                | crate::scheduler::TransferError::Io(_),
            ) => false,
        }
    }
}

async fn advance_task(
    task_id: TaskId,
    reconciler: Reconciler,
    transfers: TransferExecutor,
    _stage: StagePermit,
) -> StageOutcome {
    let result = advance_task_inner(task_id, &reconciler, &transfers).await;
    // A stage that just failed the task for good leaves files no retry reads.
    if let Err(error) = transfers.release_unneeded_workspace(task_id).await {
        tracing::warn!(%task_id, %error, "Unneeded task temporary files were not released");
    }
    StageOutcome { task_id, result }
}

async fn advance_task_inner(
    task_id: TaskId,
    reconciler: &Reconciler,
    transfers: &TransferExecutor,
) -> Result<bool, StageError> {
    loop {
        let report = reconciler.reconcile_task_id(task_id, Utc::now()).await?;
        let Some(command) = report.command_kind(task_id) else {
            return Ok(true);
        };
        match command {
            RecoveryCommandKind::Upload
            | RecoveryCommandKind::Download
            | RecoveryCommandKind::Verify
            | RecoveryCommandKind::Publish
            | RecoveryCommandKind::Cleanup => {
                let advanced = match transfers.dispatch_recovery_live(&report).await {
                    // The task waits for its worker, whose health records why.
                    Err(crate::scheduler::TransferError::WorkerRejected(error)) => {
                        reconciler
                            .defer_rejected_worker(task_id, &error, Utc::now())
                            .await?;
                        return Ok(true);
                    }
                    result => result?,
                };
                if !advanced.contains(&task_id) {
                    return Ok(true);
                }
            }
            RecoveryCommandKind::Submit | RecoveryCommandKind::Poll => {
                return Ok(true);
            }
            RecoveryCommandKind::AwaitReservation | RecoveryCommandKind::Terminal => {
                return Ok(false);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::lifecycle::LifecycleError;
    use crate::recovery::RecoveryError;
    use crate::scheduler::TransferError;

    use super::StageError;

    #[test]
    fn attempt_mismatch_is_retryable_for_both_recovery_and_transfer_stages() {
        for error in [
            StageError::Recovery(RecoveryError::Lifecycle(LifecycleError::Conflict)),
            StageError::Recovery(RecoveryError::Lifecycle(LifecycleError::AttemptMismatch)),
            StageError::Transfer(TransferError::Lifecycle(LifecycleError::Conflict)),
            StageError::Transfer(TransferError::Lifecycle(LifecycleError::AttemptMismatch)),
        ] {
            assert!(error.retryable(), "expected retryable: {error}");
        }

        for error in [
            StageError::Recovery(RecoveryError::Lifecycle(LifecycleError::IllegalCommand)),
            StageError::Recovery(RecoveryError::Lifecycle(LifecycleError::AttemptRequired)),
            StageError::Recovery(RecoveryError::Lifecycle(
                LifecycleError::RemoteStateAmbiguous,
            )),
            StageError::Recovery(RecoveryError::Lifecycle(
                LifecycleError::PublicationAmbiguous,
            )),
            StageError::Transfer(TransferError::Lifecycle(LifecycleError::IllegalCommand)),
            StageError::Transfer(TransferError::Lifecycle(LifecycleError::AttemptRequired)),
            StageError::Transfer(TransferError::Lifecycle(
                LifecycleError::RemoteEvidenceMismatch,
            )),
            StageError::Transfer(TransferError::Lifecycle(
                LifecycleError::WorkspaceEvidenceMismatch,
            )),
        ] {
            assert!(!error.retryable(), "expected fatal: {error}");
        }
    }
}
