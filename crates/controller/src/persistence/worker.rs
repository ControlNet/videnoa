use sqlx::Row;

use crate::domain::{ComputeSlots, WorkerApiUrl, WorkerCapabilities, WorkerId, WorkerName};

use super::codec::{
    boolean, decode_json, encode_json, parse_brand, parse_optional_timestamp, parse_timestamp,
    rust_u32, rust_u64, sqlite_u64, timestamp,
};
use super::models::{
    CasOutcome, NewWorker, WorkerHealthUpdate, WorkerRecord, WorkerUpdate, WorkerUpdateOutcome,
};
use super::status_sql::COMPUTE;
use super::{PersistenceError, Store};

impl Store {
    /// # Errors
    /// Returns an error when `SQLite` access or capability encoding fails.
    pub async fn insert_worker(&self, worker: &NewWorker) -> Result<(), PersistenceError> {
        let capabilities = WorkerCapabilities {
            workflows: Vec::new(),
            invalid_workflows: Vec::new(),
            refreshed_at: None,
        };
        sqlx::query(
            "INSERT INTO workers (
                id, name, api_url, enabled, online, compute_slots, capabilities_json, password,
                created_at_ms, updated_at_ms
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(worker.id.to_string())
        .bind(worker.name.as_str())
        .bind(worker.api_url.as_url().as_str())
        .bind(worker.enabled)
        .bind(worker.online)
        .bind(i64::from(worker.compute_slots.get()))
        .bind(encode_json("capabilities_json", &capabilities)?)
        .bind(
            worker
                .password
                .as_ref()
                .map(crate::domain::SecretString::expose),
        )
        .bind(timestamp(worker.created_at))
        .bind(timestamp(worker.created_at))
        .execute(self.database.pool())
        .await?;
        Ok(())
    }

    /// # Errors
    /// Returns an error when `SQLite` access or persisted decoding fails.
    pub async fn worker(&self, id: WorkerId) -> Result<Option<WorkerRecord>, PersistenceError> {
        let sql = format!("{WORKER_COLUMNS} WHERE id = ?");
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id.to_string())
            .fetch_optional(self.database.pool())
            .await?
            .as_ref()
            .map(map_worker)
            .transpose()
    }

    /// # Errors
    /// Returns an error when `SQLite` access or value encoding fails.
    pub async fn update_worker(
        &self,
        update: &WorkerUpdate,
    ) -> Result<WorkerUpdateOutcome, PersistenceError> {
        let mut transaction = self.database.pool().begin().await?;
        let sql = format!(
            "UPDATE workers SET password = CASE WHEN ? THEN ? ELSE password END,
                online = CASE WHEN (? OR api_url <> ?) THEN 0 ELSE online END,
                next_health_check_at_ms = CASE WHEN (? OR api_url <> ?) THEN NULL ELSE next_health_check_at_ms END,
                health_retry_count = CASE WHEN (? OR api_url <> ?) THEN 0 ELSE health_retry_count END,
                capabilities_json = CASE WHEN (? OR api_url <> ?) THEN '{{\"workflows\":[],\"refreshed_at\":null}}' ELSE capabilities_json END,
                last_error = CASE WHEN (? OR api_url <> ?) THEN NULL ELSE last_error END,
                name = ?, api_url = ?, enabled = ?, compute_slots = ?,
                version = version + 1, updated_at_ms = ?
             WHERE id = ? AND version = ?
               AND (SELECT COUNT(*) FROM tasks assigned
                    WHERE assigned.worker_id = workers.id
                      AND assigned.status IN {COMPUTE}) <= ?
             RETURNING version",
            COMPUTE = *COMPUTE,
        );
        let updated_version: Option<i64> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(update.password.is_some())
            .bind(
                update
                    .password
                    .as_ref()
                    .and_then(Option::as_ref)
                    .map(crate::domain::SecretString::expose),
            )
            .bind(update.password.is_some())
            .bind(update.api_url.as_url().as_str())
            .bind(update.password.is_some())
            .bind(update.api_url.as_url().as_str())
            .bind(update.password.is_some())
            .bind(update.api_url.as_url().as_str())
            .bind(update.password.is_some())
            .bind(update.api_url.as_url().as_str())
            .bind(update.password.is_some())
            .bind(update.api_url.as_url().as_str())
            .bind(update.name.as_str())
            .bind(update.api_url.as_url().as_str())
            .bind(update.enabled)
            .bind(i64::from(update.compute_slots.get()))
            .bind(timestamp(update.updated_at))
            .bind(update.id.to_string())
            .bind(sqlite_u64("expected_version", update.expected_version)?)
            .bind(i64::from(update.compute_slots.get()))
            .fetch_optional(&mut *transaction)
            .await?;
        let outcome = if let Some(version) = updated_version {
            WorkerUpdateOutcome::Applied {
                new_version: rust_u64("version", version)?,
            }
        } else {
            let sql = format!(
                "SELECT worker.version,
                    (SELECT COUNT(*) FROM tasks assigned
                     WHERE assigned.worker_id = worker.id
                       AND assigned.status IN {COMPUTE})
                 FROM workers worker WHERE worker.id = ?",
                COMPUTE = *COMPUTE,
            );
            let state: Option<(i64, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
                .bind(update.id.to_string())
                .fetch_optional(&mut *transaction)
                .await?;
            match state {
                Some((version, used_slots))
                    if rust_u64("version", version)? == update.expected_version
                        && rust_u64("used_slots", used_slots)?
                            > u64::from(update.compute_slots.get()) =>
                {
                    WorkerUpdateOutcome::CapacityBelowUsage
                }
                Some(_) | None => WorkerUpdateOutcome::Conflict,
            }
        };
        transaction.commit().await?;
        Ok(outcome)
    }

    /// # Errors
    /// Returns an error when `SQLite` access or health encoding fails.
    pub async fn update_worker_health(
        &self,
        update: &WorkerHealthUpdate,
    ) -> Result<CasOutcome, PersistenceError> {
        let refreshed_at = update.capabilities.refreshed_at.map(timestamp);
        let result = sqlx::query(
            "UPDATE workers SET online = ?, capabilities_json = ?, capabilities_refreshed_at_ms = ?,
                last_seen_at_ms = ?, health_retry_count = ?, next_health_check_at_ms = ?,
                last_error = ?, version = version + 1, updated_at_ms = ?
             WHERE id = ? AND version = ?",
        )
        .bind(update.online)
        .bind(encode_json("capabilities_json", &update.capabilities)?)
        .bind(refreshed_at)
        .bind(update.last_seen_at.map(timestamp))
        .bind(i64::from(update.health_retry_count))
        .bind(update.next_health_check_at.map(timestamp))
        .bind(update.last_error.as_deref())
        .bind(timestamp(update.updated_at))
        .bind(update.id.to_string())
        .bind(sqlite_u64("expected_version", update.expected_version)?)
        .execute(self.database.pool())
        .await?;
        Ok(cas(result.rows_affected(), update.expected_version))
    }

    /// # Errors
    /// Returns an error when `SQLite` access or count conversion fails.
    pub async fn worker_used_slots(&self, id: WorkerId) -> Result<u64, PersistenceError> {
        let sql = format!(
            "SELECT COUNT(*) FROM tasks WHERE worker_id = ? AND status IN {COMPUTE}",
            COMPUTE = *COMPUTE,
        );
        let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(id.to_string())
            .fetch_one(self.database.pool())
            .await?;
        rust_u64("used_slots", count)
    }
}

pub(super) const WORKER_COLUMNS: &str =
    "SELECT password, id, version, name, api_url, enabled, online, compute_slots,
    capabilities_json, last_seen_at_ms, last_assigned_at_ms, health_retry_count,
    next_health_check_at_ms, created_at_ms, updated_at_ms, last_error
    FROM workers";

pub(super) fn map_worker(row: &sqlx::sqlite::SqliteRow) -> Result<WorkerRecord, PersistenceError> {
    let api_url_value: String = row.try_get("api_url")?;
    let api_url = WorkerApiUrl::parse(&api_url_value)
        .map_err(|_| super::codec::corrupt("api_url", api_url_value))?;
    let slots = rust_u64("compute_slots", row.try_get("compute_slots")?)?;
    Ok(WorkerRecord {
        password: row
            .try_get::<Option<String>, _>("password")?
            .map(crate::domain::SecretString::new),
        id: parse_brand::<WorkerId>("id", row.try_get("id")?)?,
        version: rust_u64("version", row.try_get("version")?)?,
        name: WorkerName::new(row.try_get::<String, _>("name")?),
        api_url,
        enabled: boolean("enabled", row.try_get("enabled")?)?,
        online: boolean("online", row.try_get("online")?)?,
        compute_slots: ComputeSlots::try_from(slots)
            .map_err(|_| super::codec::corrupt("compute_slots", slots))?,
        capabilities: decode_json("capabilities_json", row.try_get("capabilities_json")?)?,
        last_seen_at: parse_optional_timestamp("last_seen_at_ms", row.try_get("last_seen_at_ms")?)?,
        last_assigned_at: parse_optional_timestamp(
            "last_assigned_at_ms",
            row.try_get("last_assigned_at_ms")?,
        )?,
        health_retry_count: rust_u32("health_retry_count", row.try_get("health_retry_count")?)?,
        next_health_check_at: parse_optional_timestamp(
            "next_health_check_at_ms",
            row.try_get("next_health_check_at_ms")?,
        )?,
        created_at: parse_timestamp("created_at_ms", row.try_get("created_at_ms")?)?,
        updated_at: parse_timestamp("updated_at_ms", row.try_get("updated_at_ms")?)?,
        last_error: row.try_get("last_error")?,
    })
}

fn cas(rows: u64, expected_version: u64) -> CasOutcome {
    if rows == 1 {
        CasOutcome::Applied {
            new_version: expected_version + 1,
        }
    } else {
        CasOutcome::Conflict
    }
}

#[cfg(test)]
mod tests {
    use chrono::DateTime;
    use tempfile::TempDir;

    use crate::domain::{
        ComputeSlots, SecretString, WorkerApiUrl, WorkerCapabilities, WorkerId, WorkerName,
    };
    use crate::persistence::{
        CasOutcome, Database, DatabaseOptions, NewWorker, Store, WorkerHealthUpdate, WorkerUpdate,
        WorkerUpdateOutcome,
    };

    async fn set_auth_error(
        store: &Store,
        worker_id: WorkerId,
        expected_version: u64,
        auth_error: &str,
        now: DateTime<chrono::Utc>,
    ) -> Result<u64, Box<dyn std::error::Error>> {
        let outcome = store
            .update_worker_health(&WorkerHealthUpdate {
                id: worker_id,
                expected_version,
                online: false,
                capabilities: WorkerCapabilities {
                    workflows: Vec::new(),
                    invalid_workflows: Vec::new(),
                    refreshed_at: None,
                },
                last_seen_at: None,
                health_retry_count: 1,
                next_health_check_at: None,
                last_error: Some(auth_error.to_owned()),
                updated_at: now,
            })
            .await?;
        let CasOutcome::Applied { new_version } = outcome else {
            return Err("expected CAS health update to apply".into());
        };
        Ok(new_version)
    }

    #[tokio::test]
    async fn update_worker_clears_last_error_only_on_password_or_api_url_change(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let directory = TempDir::new()?;
        let database = Database::open(DatabaseOptions::new(
            directory.path().join("controller.sqlite3"),
        ))
        .await?;
        let store = Store::new(database);
        let now = DateTime::from_timestamp_millis(1_700_000_000_000).expect("timestamp");
        let worker_id = WorkerId::random();
        let api_url = WorkerApiUrl::parse("http://127.0.0.1:3000")?;

        store
            .insert_worker(&NewWorker {
                password: Some(SecretString::new("old-secret".to_owned())),
                id: worker_id,
                name: WorkerName::new("worker-a"),
                api_url: api_url.clone(),
                enabled: false,
                online: false,
                compute_slots: ComputeSlots::try_from(1_u64)?,
                created_at: now,
            })
            .await?;

        let auth_error = "worker authentication failed; check the saved worker password";
        let version = set_auth_error(&store, worker_id, 0, auth_error, now).await?;
        assert_eq!(version, 1);

        // Name-only edit preserves last_error.
        let name_edit = store
            .update_worker(&WorkerUpdate {
                password: None,
                id: worker_id,
                expected_version: version,
                name: WorkerName::new("worker-b"),
                api_url: api_url.clone(),
                enabled: false,
                compute_slots: ComputeSlots::try_from(1_u64)?,
                updated_at: now,
            })
            .await?;
        assert_eq!(name_edit, WorkerUpdateOutcome::Applied { new_version: 2 });
        let after_name = store.worker(worker_id).await?.expect("worker");
        assert_eq!(after_name.last_error.as_deref(), Some(auth_error));

        // Password edit clears last_error.
        let password_edit = store
            .update_worker(&WorkerUpdate {
                password: Some(Some(SecretString::new("new-secret".to_owned()))),
                id: worker_id,
                expected_version: 2,
                name: WorkerName::new("worker-b"),
                api_url,
                enabled: false,
                compute_slots: ComputeSlots::try_from(1_u64)?,
                updated_at: now,
            })
            .await?;
        assert_eq!(
            password_edit,
            WorkerUpdateOutcome::Applied { new_version: 3 }
        );
        let after_password = store.worker(worker_id).await?.expect("worker");
        assert_eq!(after_password.last_error, None);

        // Set last_error again and verify api_url edit clears it too.
        let version = set_auth_error(&store, worker_id, 3, auth_error, now).await?;
        assert_eq!(version, 4);

        let url_edit = store
            .update_worker(&WorkerUpdate {
                password: None,
                id: worker_id,
                expected_version: version,
                name: WorkerName::new("worker-b"),
                api_url: WorkerApiUrl::parse("http://127.0.0.1:3001")?,
                enabled: false,
                compute_slots: ComputeSlots::try_from(1_u64)?,
                updated_at: now,
            })
            .await?;
        assert_eq!(url_edit, WorkerUpdateOutcome::Applied { new_version: 5 });
        let after_url = store.worker(worker_id).await?.expect("worker");
        assert_eq!(after_url.last_error, None);
        Ok(())
    }
}
