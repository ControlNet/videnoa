use sqlx::Row;

use super::codec::{encode_json, parse_brand, sqlite_u64, task_source, timestamp};
use super::models::{empty_progress, NewTask, TaskRecord};
use super::status_sql::TERMINAL;
use super::task_row::{map_task, TASK_COLUMNS};
use super::{PersistenceError, Store};

#[derive(Clone, Debug)]
pub(crate) struct RecoveryScan {
    after: Option<(i64, crate::domain::TaskId)>,
    through: (i64, crate::domain::TaskId),
}

impl RecoveryScan {
    pub(crate) fn advance(&mut self, task: &TaskRecord) {
        self.after = Some((timestamp(task.updated_at), task.id));
    }
}

impl Store {
    // Persist the size before PUT so crash recovery checks the uploaded version of the input.
    pub(crate) async fn refresh_upload_size(
        &self,
        task: &TaskRecord,
        size: u64,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<super::CasOutcome, PersistenceError> {
        let result = sqlx::query(
            "UPDATE tasks SET input_size = ?, version = version + 1, updated_at_ms = ?
             WHERE id = ? AND version = ? AND status = 'uploading'
               AND cancel_requested_at_ms IS NULL",
        )
        .bind(sqlite_u64("input_size", size)?)
        .bind(timestamp(now))
        .bind(task.id.to_string())
        .bind(sqlite_u64("task_version", task.version)?)
        .execute(self.database.pool())
        .await?;
        Ok(if result.rows_affected() == 1 {
            super::CasOutcome::Applied {
                new_version: task.version + 1,
            }
        } else {
            super::CasOutcome::Conflict
        })
    }

    /// # Errors
    /// Returns an error when `SQLite` access or task encoding fails.
    pub async fn insert_task(&self, task: &NewTask) -> Result<(), PersistenceError> {
        let mut connection = self.database.pool().acquire().await?;
        insert_task_on(&mut connection, task).await?;
        crate::logging::task_created(task);
        Ok(())
    }

    /// # Errors
    /// Returns an error when `SQLite` access or persisted decoding fails.
    pub async fn task(
        &self,
        id: crate::domain::TaskId,
    ) -> Result<Option<TaskRecord>, PersistenceError> {
        let sql = format!("SELECT {TASK_COLUMNS} FROM tasks WHERE id = ?");
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id.to_string())
            .fetch_optional(self.database.pool())
            .await?
            .as_ref()
            .map(map_task)
            .transpose()
    }

    /// # Errors
    /// Returns an error when `SQLite` access or persisted decoding fails.
    pub(crate) async fn begin_recovery_scan(
        &self,
    ) -> Result<Option<RecoveryScan>, PersistenceError> {
        let sql = format!(
            "SELECT updated_at_ms, id FROM tasks WHERE status NOT IN {TERMINAL}
             ORDER BY updated_at_ms DESC, id DESC LIMIT 1",
            TERMINAL = *TERMINAL,
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .fetch_optional(self.database.pool())
            .await?;
        row.map(|row| {
            let updated_at_ms = row.try_get("updated_at_ms")?;
            let id: String = row.try_get("id")?;
            Ok(RecoveryScan {
                after: None,
                through: (updated_at_ms, parse_brand("id", &id)?),
            })
        })
        .transpose()
    }

    /// # Errors
    /// Returns an error when `SQLite` access or persisted decoding fails.
    pub(crate) async fn recovery_tasks(
        &self,
        scan: &RecoveryScan,
        limit: std::num::NonZeroU16,
    ) -> Result<Vec<TaskRecord>, PersistenceError> {
        let sql = match scan.after {
            Some(_) => format!(
                "SELECT {TASK_COLUMNS} FROM tasks
                 WHERE status NOT IN {TERMINAL}
                   AND (updated_at_ms, id) > (?, ?)
                   AND (updated_at_ms, id) <= (?, ?)
                 ORDER BY updated_at_ms ASC, id ASC LIMIT ?",
                TERMINAL = *TERMINAL,
            ),
            None => format!(
                "SELECT {TASK_COLUMNS} FROM tasks
                 WHERE status NOT IN {TERMINAL}
                   AND (updated_at_ms, id) <= (?, ?)
                 ORDER BY updated_at_ms ASC, id ASC LIMIT ?",
                TERMINAL = *TERMINAL,
            ),
        };
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        if let Some((updated_at_ms, id)) = scan.after {
            query = query.bind(updated_at_ms).bind(id.to_string());
        }
        let rows = query
            .bind(scan.through.0)
            .bind(scan.through.1.to_string())
            .bind(i64::from(limit.get()))
            .fetch_all(self.database.pool())
            .await?;
        rows.iter().map(map_task).collect()
    }

    /// # Errors
    /// Returns an error when `SQLite` access or count conversion fails.
    pub async fn count_attempts_for_tasks(
        &self,
        task_ids: &[crate::domain::TaskId],
    ) -> Result<u64, PersistenceError> {
        let mut query =
            sqlx::QueryBuilder::new("SELECT COUNT(*) FROM task_attempts WHERE task_id IN (");
        let mut separated = query.separated(", ");
        for task_id in task_ids {
            separated.push_bind(task_id.to_string());
        }
        separated.push_unseparated(")");
        let count: i64 = query
            .build()
            .fetch_one(self.database.pool())
            .await?
            .try_get(0)?;
        super::codec::rust_u64("attempt_count", count)
    }
}

pub(crate) async fn insert_task_on(
    connection: &mut sqlx::SqliteConnection,
    task: &NewTask,
) -> Result<(), PersistenceError> {
    let progress = encode_json("progress_json", &empty_progress())?;
    sqlx::query(
        "INSERT INTO tasks (
                id, status, input_path, output_path, input_extension, output_extension,
                workflow, priority, source, source_reference, input_size, input_mtime_ms,
                input_identity, input_content_identity, progress_json, created_at_ms, updated_at_ms
             ) VALUES (?, 'queued', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(task.id.to_string())
    .bind(task.request.input_path.as_str())
    .bind(task.request.output_path.as_str())
    .bind(task.input_extension.as_str())
    .bind(task.output_extension.as_str())
    .bind(task.request.workflow.as_str())
    .bind(task.request.priority)
    .bind(task_source(task.request.source))
    .bind(
        task.request
            .source_reference
            .as_ref()
            .map(crate::domain::SourceReference::as_str),
    )
    .bind(sqlite_u64("input_size", task.input_size)?)
    .bind(timestamp(task.input_mtime))
    .bind(task.input_identity.as_bytes().as_slice())
    .bind(task.input_content_identity.as_bytes().as_slice())
    .bind(progress)
    .bind(timestamp(task.created_at))
    .bind(timestamp(task.created_at))
    .execute(connection)
    .await?;
    Ok(())
}
