use std::sync::LazyLock;

use sqlx::Row;

use super::codec::{parse_brand, rust_u64};
use super::models::{SchedulerCandidate, UploadCandidateRecord};
use super::status_sql::{COMPUTE, STAGE_IN};
use super::{PersistenceError, Store};
use crate::domain::{TaskId, WorkerId};

impl Store {
    /// Selects the next durable task/worker pair without claiming it.
    ///
    /// # Errors
    /// Returns an error when `SQLite` cannot evaluate scheduler eligibility.
    pub async fn scheduler_candidate(
        &self,
    ) -> Result<Option<SchedulerCandidate>, PersistenceError> {
        let policy = self.config_manager().scheduler();
        let row = sqlx::query(sqlx::AssertSqlSafe(SCHEDULER_CANDIDATE_SQL.as_str()))
            .bind(policy.paused)
            .bind(i64::from(policy.prefetch_per_worker))
            .fetch_optional(self.database.pool())
            .await?;
        row.as_ref().map(map_candidate).transpose()
    }

    /// Selects reserved upload work with idle-worker feeds first.
    ///
    /// # Errors
    /// Returns an error when `SQLite` cannot evaluate the upload queue.
    pub async fn upload_candidates(
        &self,
        limit: u16,
    ) -> Result<Vec<UploadCandidateRecord>, PersistenceError> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(UPLOAD_CANDIDATES_SQL.as_str()))
            .bind(self.config_manager().scheduler().paused)
            .bind(i64::from(limit))
            .fetch_all(self.database.pool())
            .await?;
        rows.iter().map(map_upload_candidate).collect()
    }
}

fn map_candidate(row: &sqlx::sqlite::SqliteRow) -> Result<SchedulerCandidate, PersistenceError> {
    Ok(SchedulerCandidate {
        task_id: parse_brand::<TaskId>("task_id", row.try_get("task_id")?)?,
        task_version: rust_u64("task_version", row.try_get("task_version")?)?,
        worker_id: parse_brand::<WorkerId>("worker_id", row.try_get("worker_id")?)?,
        idle_feed: row.try_get::<i64, _>("idle_feed")? == 1,
    })
}

fn map_upload_candidate(
    row: &sqlx::sqlite::SqliteRow,
) -> Result<UploadCandidateRecord, PersistenceError> {
    Ok(UploadCandidateRecord {
        task_id: parse_brand::<TaskId>("task_id", row.try_get("task_id")?)?,
        worker_id: parse_brand::<WorkerId>("worker_id", row.try_get("worker_id")?)?,
        idle_feed: row.try_get::<i64, _>("upload_rank")? == 0,
    })
}

static SCHEDULER_CANDIDATE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "WITH worker_load AS (
    SELECT w.id,
        (SELECT COUNT(*) FROM tasks pending
         WHERE pending.worker_id = w.id
           AND pending.status IN {STAGE_IN}) AS pending_slots,
        (SELECT COUNT(*) FROM tasks active
         WHERE active.worker_id = w.id
           AND active.status IN {COMPUTE}) AS active_compute
    FROM workers w
)
SELECT t.id AS task_id, t.version AS task_version, w.id AS worker_id,
    CASE WHEN load.pending_slots < MAX(w.compute_slots - load.active_compute, 0) THEN 1 ELSE 0 END AS idle_feed
FROM tasks t
JOIN workers w
JOIN worker_load load ON load.id = w.id
WHERE t.status = 'queued' AND ? = 0
  AND (t.requested_worker_id IS NULL OR t.requested_worker_id = w.id)
  AND w.enabled = 1 AND w.online = 1
  AND EXISTS (
      SELECT 1 FROM json_each(w.capabilities_json, '$.workflows') capability
      WHERE json_extract(capability.value, '$.name') = t.workflow
  )
  AND load.pending_slots < MAX(w.compute_slots - load.active_compute, 0) + ?
ORDER BY t.priority DESC, t.created_at_ms ASC, t.id ASC,
         load.active_compute ASC, load.pending_slots ASC, w.last_assigned_at_ms ASC, w.id ASC
LIMIT 1",
        STAGE_IN = *STAGE_IN,
        COMPUTE = *COMPUTE,
    )
});

static UPLOAD_CANDIDATES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT t.id AS task_id, t.worker_id,
    CASE WHEN (
        SELECT COUNT(*) FROM tasks stage_in
        WHERE stage_in.worker_id = t.worker_id
          AND (stage_in.status IN ('uploading', 'staged') OR (
              stage_in.status = 'reserved' AND
              (stage_in.priority > t.priority
                OR (stage_in.priority = t.priority AND stage_in.created_at_ms < t.created_at_ms)
                OR (stage_in.priority = t.priority AND stage_in.created_at_ms = t.created_at_ms AND stage_in.id < t.id))
          ))
    ) < MAX((SELECT compute_slots FROM workers WHERE id = t.worker_id) - (
            SELECT COUNT(*) FROM tasks active
            WHERE active.worker_id = t.worker_id
              AND active.status IN {COMPUTE}
        ), 0)
        THEN 0 ELSE 1 END AS upload_rank
FROM tasks t
WHERE t.status = 'reserved' AND ? = 0
ORDER BY upload_rank ASC, t.priority DESC, t.created_at_ms ASC, t.id ASC
LIMIT ?",
        COMPUTE = *COMPUTE,
    )
});
