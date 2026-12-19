use chrono::{DateTime, Utc};

use crate::domain::TaskId;
use crate::lifecycle::{AttemptCas, RequeueRetryWrite, RetryWrite};

use super::codec::{encode_json, sqlite_u64, task_status, timestamp};
use super::models::empty_progress;
use super::{CasOutcome, PersistenceError, Store};

impl Store {
    pub(crate) async fn retry_lifecycle_stage(
        &self,
        write: &RetryWrite,
    ) -> Result<CasOutcome, PersistenceError> {
        let mut transaction = self.database.pool().begin().await?;
        let occurred_at = timestamp(write.occurred_at);
        let status = task_status(write.target);
        let result = sqlx::query(
            "UPDATE tasks SET status = ?, failure_stage = NULL, failure_code = NULL,
                failure_message = NULL, failure_retryable = NULL, retry_count = 0,
                next_retry_at_ms = NULL, version = version + 1, updated_at_ms = ?,
                upload_started_at_ms = CASE WHEN ? = 'uploading' THEN ? ELSE upload_started_at_ms END,
                download_started_at_ms = CASE WHEN ? = 'downloading' THEN ? ELSE download_started_at_ms END,
                verified_at_ms = CASE WHEN ? = 'verifying' THEN ? ELSE verified_at_ms END,
                publishing_started_at_ms = CASE WHEN ? = 'publishing' THEN ? ELSE publishing_started_at_ms END,
                remote_cleanup_started_at_ms = CASE WHEN ? = 'remote_cleanup' THEN ? ELSE remote_cleanup_started_at_ms END
             WHERE id = ? AND status = 'failed' AND version = ? AND discarded_at_ms IS NULL",
        )
        .bind(status)
        .bind(occurred_at)
        .bind(status).bind(occurred_at)
        .bind(status).bind(occurred_at)
        .bind(status).bind(occurred_at)
        .bind(status).bind(occurred_at)
        .bind(status).bind(occurred_at)
        .bind(write.task_id.to_string())
        .bind(sqlite_u64("task_version", write.task_version)?)
        .execute(&mut *transaction)
        .await?;
        if result.rows_affected() != 1 {
            transaction.rollback().await?;
            return Ok(CasOutcome::Conflict);
        }
        let result = sqlx::query(
            "UPDATE task_attempts SET status = ?, failure_stage = NULL, failure_code = NULL,
                failure_message = NULL, failure_retryable = NULL, retry_count = 0,
                next_retry_at_ms = NULL, completed_at_ms = NULL, version = version + 1,
                updated_at_ms = ?,
                submission_owner = CASE WHEN ? IN ('uploading', 'staged') THEN NULL ELSE submission_owner END
             WHERE id = ? AND status = 'failed' AND version = ? AND worker_id IS NOT NULL",
        )
        .bind(status)
        .bind(occurred_at)
        .bind(status)
        .bind(write.attempt.id.to_string())
        .bind(sqlite_u64("attempt_version", write.attempt.version)?)
        .execute(&mut *transaction)
        .await?;
        if result.rows_affected() != 1 {
            transaction.rollback().await?;
            return Ok(CasOutcome::Conflict);
        }
        transaction.commit().await?;
        tracing::info!(task_id = %write.task_id, attempt_id = %write.attempt.id, to = status, "Task retry requested");
        Ok(CasOutcome::Applied {
            new_version: write.task_version + 1,
        })
    }

    pub(crate) async fn requeue_failed_task(
        &self,
        write: &RequeueRetryWrite,
    ) -> Result<CasOutcome, PersistenceError> {
        let occurred_at = timestamp(write.occurred_at);
        // The next reservation starts a new attempt, which must not inherit
        // the stage times of the failed one.
        let sql = format!(
            "UPDATE tasks SET status = 'queued', worker_id = NULL, requested_worker_id = ?,
                failure_stage = NULL, failure_code = NULL, failure_message = NULL,
                failure_retryable = NULL, retry_count = 0, next_retry_at_ms = NULL,
                cancel_requested_at_ms = NULL, progress_json = ?, version = version + 1,
                updated_at_ms = ?, reserved_at_ms = NULL, {STAGE_TIMES_CLEARED}
             WHERE id = ? AND status = 'failed' AND version = ? AND discarded_at_ms IS NULL
               AND EXISTS (
                   SELECT 1 FROM task_attempts
                   WHERE id = ? AND task_id = ? AND status = 'failed' AND version = ?
               )
               AND EXISTS (SELECT 1 FROM workers WHERE id = ?)",
            STAGE_TIMES_CLEARED = super::reservation::STAGE_TIMES_CLEARED,
        );
        let result = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(write.requested_worker_id.to_string())
            .bind(encode_json("progress_json", &empty_progress())?)
            .bind(occurred_at)
            .bind(write.task_id.to_string())
            .bind(sqlite_u64("task_version", write.task_version)?)
            .bind(write.attempt.id.to_string())
            .bind(write.task_id.to_string())
            .bind(sqlite_u64("attempt_version", write.attempt.version)?)
            // A worker deleted since the request was checked is a stale request.
            .bind(write.requested_worker_id.to_string())
            .execute(self.database.pool())
            .await?;
        if result.rows_affected() != 1 {
            return Ok(CasOutcome::Conflict);
        }
        tracing::info!(task_id = %write.task_id, failed_attempt_id = %write.attempt.id, requested_worker_id = %write.requested_worker_id, "Task requeued for retry");
        Ok(CasOutcome::Applied {
            new_version: write.task_version + 1,
        })
    }

    /// Forgets where a failed attempt's input and output are on its Worker,
    /// before the folder holding them is deleted, and which Controller owned
    /// its failed submission. The task stays failed; a retry of the attempt
    /// then uploads its input again and submits it afresh. Returns the
    /// attempt's new version.
    pub(crate) async fn forget_failed_attempt_remote_paths(
        &self,
        task_id: TaskId,
        task_version: u64,
        attempt: &AttemptCas,
        occurred_at: DateTime<Utc>,
    ) -> Result<CasOutcome, PersistenceError> {
        let result = sqlx::query(
            "UPDATE task_attempts SET remote_input_path = NULL, remote_output_path = NULL,
                submission_owner = NULL, version = version + 1, updated_at_ms = ?
             WHERE id = ? AND task_id = ? AND status = 'failed' AND version = ?
               AND remote_job_id IS NULL
               AND EXISTS (
                   SELECT 1 FROM tasks
                   WHERE id = ? AND status = 'failed' AND version = ?
                     AND discarded_at_ms IS NULL
               )",
        )
        .bind(timestamp(occurred_at))
        .bind(attempt.id.to_string())
        .bind(task_id.to_string())
        .bind(sqlite_u64("attempt_version", attempt.version)?)
        .bind(task_id.to_string())
        .bind(sqlite_u64("task_version", task_version)?)
        .execute(self.database.pool())
        .await?;
        if result.rows_affected() != 1 {
            return Ok(CasOutcome::Conflict);
        }
        Ok(CasOutcome::Applied {
            new_version: attempt.version + 1,
        })
    }

    pub(crate) async fn discard_failed_task(
        &self,
        task_id: TaskId,
        task_version: u64,
        occurred_at: DateTime<Utc>,
    ) -> Result<CasOutcome, PersistenceError> {
        let occurred_at = timestamp(occurred_at);
        let result = sqlx::query(
            // The flag is written with the discard, so a crash before the
            // Worker folder is deleted still keeps the task from retention.
            "UPDATE tasks SET discarded_at_ms = ?,
                 discarded_worker_folder_pending = CASE WHEN worker_id IS NOT NULL THEN 1 ELSE 0 END,
                 version = version + 1, updated_at_ms = ?
             WHERE id = ? AND status = 'failed' AND version = ? AND discarded_at_ms IS NULL",
        )
        .bind(occurred_at)
        .bind(occurred_at)
        .bind(task_id.to_string())
        .bind(sqlite_u64("task_version", task_version)?)
        .execute(self.database.pool())
        .await?;
        if result.rows_affected() != 1 {
            return Ok(CasOutcome::Conflict);
        }
        tracing::info!(%task_id, "Failed task discarded");
        Ok(CasOutcome::Applied {
            new_version: task_version + 1,
        })
    }

    /// Records that a discarded task's Worker folder is gone. `updated_at`
    /// stays as it was: the discard just set it, and a task retention cleans
    /// up stays as old as it was, so the same sweep can purge it. Returns
    /// whether the flag was set.
    pub(crate) async fn clear_discarded_worker_folder_pending(
        &self,
        task_id: TaskId,
    ) -> Result<bool, PersistenceError> {
        let result = sqlx::query(
            "UPDATE tasks SET discarded_worker_folder_pending = 0, version = version + 1
             WHERE id = ? AND discarded_at_ms IS NOT NULL AND discarded_worker_folder_pending = 1",
        )
        .bind(task_id.to_string())
        .execute(self.database.pool())
        .await?;
        Ok(result.rows_affected() == 1)
    }
}
