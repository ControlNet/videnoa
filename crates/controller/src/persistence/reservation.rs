use sqlx::Row;

use super::codec::{encode_json, sqlite_u64, timestamp};
use super::models::{empty_progress, Reservation, ReservationOutcome};
use super::status_sql::{COMPUTE, STAGE_IN};
use super::{PersistenceError, Store};

/// Clears the task's stage times after reservation, which belong to its
/// current attempt.
pub(super) const STAGE_TIMES_CLEARED: &str = "upload_started_at_ms = NULL, staged_at_ms = NULL,
    submission_started_at_ms = NULL, processing_started_at_ms = NULL,
    remote_completed_at_ms = NULL, download_started_at_ms = NULL, verified_at_ms = NULL,
    publishing_started_at_ms = NULL, remote_cleanup_started_at_ms = NULL, completed_at_ms = NULL";

impl Store {
    /// # Errors
    /// Returns an error when the atomic `SQLite` reservation cannot complete.
    pub async fn reserve_task(
        &self,
        reservation: &Reservation,
    ) -> Result<ReservationOutcome, PersistenceError> {
        let _admission = self.submission_admission().read_owned().await;
        let policy = self.config_manager().scheduler();
        let mut transaction = self.database.pool().begin().await?;
        let sql = format!(
            "UPDATE tasks SET {STAGE_TIMES_CLEARED},
                status = 'reserved', worker_id = ?, requested_worker_id = NULL,
                version = version + 1, attempt_count = attempt_count + 1, updated_at_ms = ?,
                reserved_at_ms = ?
             WHERE id = ? AND status = 'queued' AND version = ?
               AND (requested_worker_id IS NULL OR requested_worker_id = ?)
               AND EXISTS (
                   SELECT 1 FROM workers worker
                   WHERE worker.id = ? AND worker.enabled = 1 AND worker.online = 1
                     AND ? = 0
                     AND EXISTS (
                         SELECT 1 FROM json_each(worker.capabilities_json, '$.workflows') capability
                         WHERE json_extract(capability.value, '$.name') = tasks.workflow
                     )
                     AND (
                         SELECT COUNT(*) FROM tasks pending
                         WHERE pending.worker_id = worker.id
                           AND pending.status IN {STAGE_IN}
                     ) < MAX(worker.compute_slots - (
                             SELECT COUNT(*) FROM tasks active
                             WHERE active.worker_id = worker.id
                               AND active.status IN {COMPUTE}
                         ), 0) + ?
               )
             RETURNING attempt_count",
            STAGE_IN = *STAGE_IN,
            COMPUTE = *COMPUTE,
        );
        let attempt_no = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(reservation.worker_id.to_string())
            .bind(timestamp(reservation.reserved_at))
            .bind(timestamp(reservation.reserved_at))
            .bind(reservation.task_id.to_string())
            .bind(sqlite_u64(
                "expected_task_version",
                reservation.expected_task_version,
            )?)
            .bind(reservation.worker_id.to_string())
            .bind(reservation.worker_id.to_string())
            .bind(policy.paused)
            .bind(i64::from(policy.prefetch_per_worker))
            .fetch_optional(&mut *transaction)
            .await?;
        let Some(attempt_no) = attempt_no else {
            transaction.rollback().await?;
            return Ok(ReservationOutcome::Conflict);
        };
        let attempt_no: i64 = attempt_no.try_get("attempt_count")?;
        sqlx::query(
            "INSERT INTO task_attempts (
                id, task_id, attempt_no, worker_id, status, submission_key,
                progress_json, created_at_ms, updated_at_ms
             ) VALUES (?, ?, ?, ?, 'reserved', ?, ?, ?, ?)",
        )
        .bind(reservation.attempt_id.to_string())
        .bind(reservation.task_id.to_string())
        .bind(attempt_no)
        .bind(reservation.worker_id.to_string())
        .bind(reservation.submission_key.to_string())
        .bind(encode_json("progress_json", &empty_progress())?)
        .bind(timestamp(reservation.reserved_at))
        .bind(timestamp(reservation.reserved_at))
        .execute(&mut *transaction)
        .await?;
        sqlx::query("UPDATE workers SET last_assigned_at_ms = ?, updated_at_ms = ? WHERE id = ?")
            .bind(timestamp(reservation.reserved_at))
            .bind(timestamp(reservation.reserved_at))
            .bind(reservation.worker_id.to_string())
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        tracing::info!(task_id = %reservation.task_id, attempt_id = %reservation.attempt_id, worker_id = %reservation.worker_id, "Task reserved on Worker");
        Ok(ReservationOutcome::Reserved(reservation.attempt_id))
    }
}
