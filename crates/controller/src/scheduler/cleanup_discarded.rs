//! Deletes the Worker folder of a discarded task, for Discard and for history
//! retention, which retries what Discard could not delete.

use crate::domain::RemoteJobId;
use crate::persistence::{AttemptRecord, Store, TaskRecord};
use crate::remote::{FileApiPath, JobStatus, PayloadLimits, VidenoaClient, VidenoaClientError};

use super::RuntimeSettings;

/// What became of a discarded task's folder on its Worker.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WorkerFolderCleanup {
    /// The folder is gone.
    Deleted,
    /// The folder stays for now: the task's job may still use it, or the
    /// Worker cannot say whether a run with the task's key was accepted.
    Kept,
    /// The Worker is unknown, offline or failed to answer, so its other
    /// folders are not worth trying now either.
    WorkerUnavailable,
}

/// Reaches the Worker of a discarded task's attempt.
#[derive(Clone)]
pub(crate) struct DiscardedWorkerFolders {
    store: Store,
    settings: RuntimeSettings,
    limits: PayloadLimits,
}

impl DiscardedWorkerFolders {
    pub(crate) const fn new(
        store: Store,
        settings: RuntimeSettings,
        limits: PayloadLimits,
    ) -> Self {
        Self {
            store,
            settings,
            limits,
        }
    }

    /// Deletes the task's folder on the Worker of `attempt` when no job can
    /// still use it: the attempt's job has ended, or, when a submission was
    /// started without a known job, the Worker confirms that the job a run
    /// with the attempt's key created has ended or fences the key so that no
    /// run with it creates one.
    pub(crate) async fn delete(
        &self,
        task: &TaskRecord,
        attempt: &AttemptRecord,
    ) -> WorkerFolderCleanup {
        let Some(worker_id) = attempt.attempt.worker_id else {
            return WorkerFolderCleanup::WorkerUnavailable;
        };
        let worker = match self.store.worker(worker_id).await {
            Ok(Some(worker)) if worker.online => worker,
            Ok(_) | Err(_) => return WorkerFolderCleanup::WorkerUnavailable,
        };
        let Ok(client) = VidenoaClient::new_with_password(
            worker.api_url,
            self.settings.remote_timeouts(),
            self.limits,
            worker.password.as_ref(),
        ) else {
            return WorkerFolderCleanup::WorkerUnavailable;
        };
        let job = match attempt.attempt.remote_job_id {
            Some(remote_job_id) => Some(remote_job_id),
            None if task.lifecycle.submission_started_at.is_some() => {
                match submitted_job(&client, attempt).await {
                    Ok(job) => job,
                    Err(outcome) => return outcome,
                }
            }
            None => None,
        };
        if let Some(remote_job_id) = job {
            // A job that may still run reads and writes the folder.
            match job_ended(&client, task, attempt, remote_job_id).await {
                Ok(true) => {}
                Ok(false) => return WorkerFolderCleanup::Kept,
                Err(error) => return unavailable_or_kept(&error),
            }
        }
        let Ok(workspace) = FileApiPath::parse(&task.id.to_string()) else {
            return WorkerFolderCleanup::Kept;
        };
        match client.delete_file(&workspace).await {
            Ok(()) | Err(VidenoaClientError::NotFound) => WorkerFolderCleanup::Deleted,
            Err(error) => {
                tracing::warn!(task_id = %task.id, %error, "Discarded task kept its Worker folder");
                unavailable_or_kept(&error)
            }
        }
    }
}

/// The job a run with the attempt's key created, after fencing the key when
/// none was. Only a protocol-2 Worker can say; an older one keeps the folder.
async fn submitted_job(
    client: &VidenoaClient,
    attempt: &AttemptRecord,
) -> Result<Option<RemoteJobId>, WorkerFolderCleanup> {
    let health = client
        .health()
        .await
        .map_err(|_| WorkerFolderCleanup::WorkerUnavailable)?;
    if !health.is_healthy() {
        return Err(WorkerFolderCleanup::WorkerUnavailable);
    }
    if !(health.protocol_supported() && health.protocol() >= 2) {
        return Err(WorkerFolderCleanup::Kept);
    }
    // Fences the key too, so a run still in flight cannot start a job in the
    // folder about to be deleted.
    client
        .cancel_submission_key(attempt.attempt.submission_key)
        .await
        .map(|receipt| receipt.map(|receipt| receipt.id))
        .map_err(|error| unavailable_or_kept(&error))
}

/// Whether the attempt's job has ended. A job that does not match the
/// attempt, or is gone, cannot be shown to have ended.
async fn job_ended(
    client: &VidenoaClient,
    task: &TaskRecord,
    attempt: &AttemptRecord,
    remote_job_id: RemoteJobId,
) -> Result<bool, VidenoaClientError> {
    let mut matched = attempt.clone();
    matched.attempt.remote_job_id = Some(remote_job_id);
    let job = client.job(remote_job_id).await?;
    Ok(
        crate::recovery::remote_job_identity_matches(task, &matched, &job)
            && matches!(
                job.status,
                JobStatus::Completed | JobStatus::Failed | JobStatus::Cancelled
            ),
    )
}

const fn unavailable_or_kept(error: &VidenoaClientError) -> WorkerFolderCleanup {
    if error.is_worker_level() {
        WorkerFolderCleanup::WorkerUnavailable
    } else {
        WorkerFolderCleanup::Kept
    }
}
