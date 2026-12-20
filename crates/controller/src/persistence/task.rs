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
            self.notify_change(super::DurableChange::Task(task.id));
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

    /// The tasks that may still use their Controller temporary files, read in
    /// one snapshot: unfinished ones, and failed ones neither discarded nor
    /// detached from a deleted Worker. `local_files_unneeded` gives the exact
    /// rule for each.
    ///
    /// # Errors
    /// Returns an error when `SQLite` access or persisted decoding fails.
    pub(crate) async fn tasks_keeping_local_files(
        &self,
    ) -> Result<Vec<TaskRecord>, PersistenceError> {
        let sql = format!(
            "SELECT {TASK_COLUMNS} FROM tasks
             WHERE status NOT IN ('completed', 'cancelled')
               AND NOT (status = 'failed'
                   AND (discarded_at_ms IS NOT NULL OR worker_id IS NULL))"
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .fetch_all(self.database.pool())
            .await?
            .iter()
            .map(map_task)
            .collect()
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

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use crate::domain::{
        InputExtension, InputPath, OutputExtension, OutputPath, TaskCreateRequest, TaskId,
        TaskSource, WorkflowName,
    };
    use crate::persistence::{
        CasOutcome, ChangeObserver, Database, DatabaseOptions, DurableChange, InputContentIdentity,
        InputIdentity, NewTask, Store,
    };

    #[tokio::test]
    async fn refreshing_the_upload_size_announces_the_task_change() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(DatabaseOptions::new(directory.path().join("test.sqlite3")))
            .await
            .unwrap();
        let store = Store::new(database);
        let changes = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&changes);
        store.observe_changes(ChangeObserver::new(move |change| {
            if let DurableChange::Task(task_id) = change {
                seen.lock().unwrap().push(task_id);
            }
        }));
        let now = chrono::Utc::now();
        let task_id = TaskId::random();
        store
            .insert_task(&NewTask {
                id: task_id,
                request: TaskCreateRequest {
                    input_path: InputPath::new("/input/video.mkv"),
                    output_path: OutputPath::new("/output/video.mp4"),
                    workflow: WorkflowName::new("test-workflow"),
                    priority: 0,
                    source: TaskSource::Api,
                    source_reference: None,
                },
                input_extension: InputExtension::new("mkv"),
                output_extension: OutputExtension::new("mp4"),
                input_size: 4096,
                input_mtime: now,
                input_identity: InputIdentity::new([1; 16]),
                input_content_identity: InputContentIdentity::new([2; 16]),
                created_at: now,
            })
            .await
            .unwrap();
        sqlx::query("UPDATE tasks SET status = 'uploading' WHERE id = ?")
            .bind(task_id.to_string())
            .execute(store.database().pool())
            .await
            .unwrap();
        let task = store.task(task_id).await.unwrap().unwrap();

        let outcome = store.refresh_upload_size(&task, 8192, now).await.unwrap();

        assert_eq!(
            outcome,
            CasOutcome::Applied {
                new_version: task.version + 1
            }
        );
        assert_eq!(*changes.lock().unwrap(), [task_id]);
    }
}
