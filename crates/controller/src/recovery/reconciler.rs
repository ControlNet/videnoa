use std::num::NonZeroU16;
use std::sync::Arc;

use chrono::{DateTime, Utc};

use crate::domain::{FailureCode, FailureStage, TaskStatus};
use crate::lifecycle::{AdvanceCommand, Lifecycle, LifecycleFailure, LifecycleService};
use crate::persistence::{AttemptRecord, Store, SubmissionOwner, TaskRecord, WorkerRecord};
use crate::remote::{VidenoaClient, VidenoaClientError};

use super::{
    local_first_command, RecoveryCommandKind, RecoveryConfig, RecoveryError, RecoveryReport,
    ShutdownCoordinator, StagePermit,
};

mod startup;

const RECOVERY_PAGE_SIZE: NonZeroU16 = match NonZeroU16::new(256) {
    Some(value) => value,
    None => NonZeroU16::MIN,
};

/// The worker a task is assigned to, with a client for it.
pub(super) struct AssignedWorker {
    pub(super) record: WorkerRecord,
    pub(super) client: VidenoaClient,
    /// The protocol its last health reply reported.
    pub(super) protocol: u32,
}

#[derive(Clone)]
pub struct Reconciler {
    pub(super) store: Store,
    pub(super) config: RecoveryConfig,
    pub(super) shutdown: ShutdownCoordinator,
    pub(super) checkpoint_observer: Arc<dyn crate::scheduler::TransferCheckpointObserver>,
    pub(super) submission_owner: SubmissionOwner,
    recovery_page_size: NonZeroU16,
}

impl Reconciler {
    #[must_use]
    pub fn new(store: Store, config: RecoveryConfig, shutdown: ShutdownCoordinator) -> Self {
        Self {
            store,
            config,
            shutdown,
            checkpoint_observer: crate::scheduler::noop_observer(),
            submission_owner: SubmissionOwner::random(),
            recovery_page_size: RECOVERY_PAGE_SIZE,
        }
    }

    #[must_use]
    pub fn with_recovery_page_size(mut self, page_size: NonZeroU16) -> Self {
        self.recovery_page_size = page_size;
        self
    }

    #[must_use]
    pub fn with_checkpoint_observer(
        mut self,
        observer: Arc<dyn crate::scheduler::TransferCheckpointObserver>,
    ) -> Self {
        self.checkpoint_observer = observer;
        self
    }

    pub(super) async fn checkpoint(&self, point: crate::scheduler::TransferCheckpointPoint) {
        self.checkpoint_observer.checkpoint(point).await;
    }

    /// Reconciles one durable task after an in-process stage advances.
    ///
    /// # Errors
    /// Returns a typed error when the task disappears or reconciliation cannot commit.
    pub async fn reconcile_task_id(
        &self,
        task_id: crate::domain::TaskId,
        now: DateTime<Utc>,
    ) -> Result<RecoveryReport, RecoveryError> {
        let task = self
            .store
            .task(task_id)
            .await?
            .ok_or(RecoveryError::Conflict)?;
        let mut report = RecoveryReport::default();
        let Some(stage) = self.shutdown.begin_stage() else {
            report.defer(task_id);
            return Ok(report);
        };
        self.reconcile_task(task, now, &stage, &mut report).await?;
        Ok(report)
    }

    /// Records on the task's worker that it refused this Controller during a
    /// transfer stage, as a task pass does for its own requests: rejected
    /// credentials block the worker, anything else backs it off.
    ///
    /// # Errors
    /// Returns a typed error when the worker health cannot be persisted.
    pub async fn defer_rejected_worker(
        &self,
        task_id: crate::domain::TaskId,
        error: &VidenoaClientError,
        now: DateTime<Utc>,
    ) -> Result<(), RecoveryError> {
        let Some(worker_id) = self
            .store
            .task(task_id)
            .await?
            .and_then(|task| task.worker_id)
        else {
            return Ok(());
        };
        let Some(worker) = self.store.worker(worker_id).await? else {
            return Ok(());
        };
        let Some(stage) = self.shutdown.begin_stage() else {
            return Ok(());
        };
        tracing::warn!(%worker_id, %task_id, %error, "Worker refused a transfer; task deferred");
        self.defer_for_worker(
            &worker,
            task_id,
            error,
            now,
            &stage,
            &mut RecoveryReport::default(),
        )
        .await
    }

    async fn reconcile_task(
        &self,
        task: TaskRecord,
        now: DateTime<Utc>,
        stage: &StagePermit,
        report: &mut RecoveryReport,
    ) -> Result<(), RecoveryError> {
        if task.status == TaskStatus::Queued {
            report.push(task.id, RecoveryCommandKind::AwaitReservation);
            return Ok(());
        }
        // A task that turned terminal since its stage started has nothing
        // left to reconcile; failing it now would rewrite its outcome.
        if task.status.is_terminal() {
            report.push(task.id, RecoveryCommandKind::Terminal);
            return Ok(());
        }
        let Some(attempt) = self.store.current_attempt(task.id).await? else {
            return self
                .fail_ambiguous(
                    &task,
                    None,
                    "durable task is missing its current attempt",
                    now,
                    stage,
                    report,
                )
                .await;
        };
        if attempt.attempt.task_id != task.id || attempt.attempt.status != task.status {
            return Err(RecoveryError::Lifecycle(
                crate::lifecycle::LifecycleError::AttemptMismatch,
            ));
        }
        if task.cancel_requested_at.is_none() {
            if let Some(command) = local_first_command(Lifecycle::recovery(task.status)) {
                report.push(task.id, command);
                return Ok(());
            }
        }
        let Some(worker_id) = task.worker_id else {
            return self
                .fail_ambiguous(
                    &task,
                    Some(&attempt),
                    "durable task is missing its assigned worker",
                    now,
                    stage,
                    report,
                )
                .await;
        };
        let Some(worker) = self.store.worker(worker_id).await? else {
            return self
                .fail_ambiguous(
                    &task,
                    Some(&attempt),
                    "assigned worker record is missing",
                    now,
                    stage,
                    report,
                )
                .await;
        };
        let client = VidenoaClient::new_with_password(
            worker.api_url.clone(),
            self.config.remote_timeouts(),
            self.config.limits,
            worker.password.as_ref(),
        )?;
        // No health reply is evidence about this task: whatever the worker
        // answered, its tasks wait for it.
        let protocol = match client.health().await {
            Ok(health) if health.is_healthy() && health.protocol_supported() => health.protocol(),
            Ok(health) => {
                let error = if health.is_healthy() {
                    VidenoaClientError::Incompatible
                } else {
                    // A status a newer worker added.
                    VidenoaClientError::MalformedPayload
                };
                return self
                    .defer_for_worker(&worker, task.id, &error, now, stage, report)
                    .await;
            }
            Err(error) => {
                return self
                    .defer_for_worker(&worker, task.id, &error, now, stage, report)
                    .await;
            }
        };
        let worker = AssignedWorker {
            record: self.recover_disabled_worker(worker, now, stage).await?,
            client,
            protocol,
        };
        if task.cancel_requested_at.is_some() {
            return self
                .reconcile_cancellation(task, attempt, &worker, now, stage, report)
                .await;
        }
        self.dispatch(task, attempt, &worker, now, stage, report)
            .await
    }

    async fn dispatch(
        &self,
        task: TaskRecord,
        attempt: AttemptRecord,
        worker: &AssignedWorker,
        now: DateTime<Utc>,
        stage: &StagePermit,
        report: &mut RecoveryReport,
    ) -> Result<(), RecoveryError> {
        match Lifecycle::recovery(task.status) {
            crate::lifecycle::RecoveryAction::AwaitReservation => {
                report.push(task.id, RecoveryCommandKind::AwaitReservation);
            }
            crate::lifecycle::RecoveryAction::BeginUpload
            | crate::lifecycle::RecoveryAction::ReconcileUpload => {
                report.push(task.id, RecoveryCommandKind::Upload);
            }
            crate::lifecycle::RecoveryAction::BeginSubmission
            | crate::lifecycle::RecoveryAction::ReconcileSubmission => {
                self.reconcile_submission(task, attempt, worker, now, stage, report)
                    .await?;
            }
            crate::lifecycle::RecoveryAction::PollProcessing => {
                self.reconcile_processing(task, attempt, worker, now, stage, report)
                    .await?;
            }
            crate::lifecycle::RecoveryAction::BeginDownload
            | crate::lifecycle::RecoveryAction::RestartDownload => {
                if task.status == TaskStatus::RemoteCompleted {
                    let _write = stage.begin_write();
                    LifecycleService::new(self.store.clone())
                        .advance(&task, &attempt, AdvanceCommand::StartDownload, now)
                        .await?;
                }
                report.push(task.id, RecoveryCommandKind::Download);
            }
            crate::lifecycle::RecoveryAction::Reverify => {
                report.push(task.id, RecoveryCommandKind::Verify);
            }
            crate::lifecycle::RecoveryAction::ReconcilePublication => {
                report.push(task.id, RecoveryCommandKind::Publish);
            }
            crate::lifecycle::RecoveryAction::RetryCleanup => {
                report.push(task.id, RecoveryCommandKind::Cleanup);
            }
            crate::lifecycle::RecoveryAction::Completed
            | crate::lifecycle::RecoveryAction::Failed
            | crate::lifecycle::RecoveryAction::Cancelled => {
                report.push(task.id, RecoveryCommandKind::Terminal);
            }
        }
        Ok(())
    }

    pub(super) async fn fail_ambiguous(
        &self,
        task: &TaskRecord,
        attempt: Option<&AttemptRecord>,
        message: &str,
        now: DateTime<Utc>,
        stage: &StagePermit,
        report: &mut RecoveryReport,
    ) -> Result<(), RecoveryError> {
        let _write = stage.begin_write();
        LifecycleService::new(self.store.clone())
            .fail_recovery(
                task,
                attempt,
                LifecycleFailure::terminal(
                    task.status,
                    failure_stage(task.status),
                    FailureCode::RemoteStateAmbiguous,
                    message,
                ),
                now,
            )
            .await?;
        report.push(task.id, RecoveryCommandKind::Terminal);
        Ok(())
    }
}

const fn failure_stage(status: TaskStatus) -> FailureStage {
    match status {
        TaskStatus::Queued | TaskStatus::Reserved => FailureStage::Reservation,
        TaskStatus::Uploading => FailureStage::Upload,
        TaskStatus::Staged | TaskStatus::Submitting => FailureStage::Submission,
        TaskStatus::Processing | TaskStatus::RemoteCompleted => FailureStage::Processing,
        TaskStatus::Downloading => FailureStage::Download,
        TaskStatus::Verifying => FailureStage::Verification,
        TaskStatus::Publishing => FailureStage::Publication,
        TaskStatus::RemoteCleanup
        | TaskStatus::Completed
        | TaskStatus::Failed
        | TaskStatus::Cancelled => FailureStage::RemoteCleanup,
    }
}
