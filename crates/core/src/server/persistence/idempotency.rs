use std::collections::HashMap;

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use rusqlite::{params, OptionalExtension, TransactionBehavior};

use super::{
    cancel_reason_to_str, parse_status, parse_timestamp, JobsPersistence, STATUS_ADMITTING,
};
use crate::server::{idempotency::RequestFingerprint, CreateJobResponse, Job};

/// Days a cancelled idempotency key keeps refusing runs. Startup prunes
/// older ones; a Controller retries a lost run within minutes, not days.
const CANCELLED_KEY_DAYS: i64 = 7;

pub(crate) enum IdempotentJobClaim {
    Created,
    InFlight,
    Replayed(CreateJobResponse),
    Conflict,
    /// No job exists for the key and a client cancelled it.
    Cancelled,
}

pub(crate) enum IdempotentJobLookup {
    Missing,
    InFlight,
    Replayed(CreateJobResponse),
    Conflict,
    /// No job exists for the key and a client cancelled it.
    Cancelled,
}

/// What cancelling an idempotency key found.
pub(crate) enum IdempotencyKeyCancellation {
    /// A run with the key was already accepted; the key is left alone.
    Accepted(CreateJobResponse),
    /// No run with the key was accepted, and none will be.
    Fenced,
}

struct PersistedIdempotencyMapping {
    id: String,
    status: String,
    created_at: String,
    fingerprint: Option<String>,
    workflow_name: String,
    params_json: Option<String>,
}

impl JobsPersistence {
    pub(crate) fn lookup_idempotent_job(
        &self,
        key: &str,
        fingerprint: &str,
    ) -> Result<IdempotentJobLookup> {
        self.with_connection(|connection| {
            let existing = Self::load_idempotency_mapping(connection, key)?;
            match Self::classify_idempotency_mapping(existing, fingerprint)? {
                IdempotentJobLookup::Missing if Self::key_cancelled(connection, key)? => {
                    Ok(IdempotentJobLookup::Cancelled)
                }
                lookup => Ok(lookup),
            }
        })
        .with_context(|| "failed to inspect durable idempotent job submission")
    }

    /// The job a run with `key` created, whatever its request was, once that
    /// run has been formally accepted into the queue.
    pub(crate) fn idempotent_job(&self, key: &str) -> Result<Option<CreateJobResponse>> {
        self.with_connection(|connection| {
            let Some(existing) = Self::load_idempotency_mapping(connection, key)? else {
                return Ok(None);
            };
            if existing.status == STATUS_ADMITTING {
                return Ok(None);
            }
            let status = parse_status(&existing.status)
                .ok_or_else(|| anyhow!("persisted idempotency job has invalid status"))?;
            Ok(Some(CreateJobResponse {
                id: existing.id,
                status: status.into(),
                created_at: parse_timestamp(&existing.created_at)?,
            }))
        })
        .with_context(|| "failed to look up durable idempotent job submission")
    }

    pub(crate) fn claim_idempotent_job(
        &self,
        key: &str,
        fingerprint: &str,
        job: &Job,
    ) -> Result<IdempotentJobClaim> {
        let row = Self::row_from_job(job)?;
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let existing = Self::load_idempotency_mapping(&transaction, key)?;

            let outcome = match Self::classify_idempotency_mapping(existing, fingerprint)? {
                IdempotentJobLookup::Missing if Self::key_cancelled(&transaction, key)? => {
                    IdempotentJobClaim::Cancelled
                }
                IdempotentJobLookup::Missing => {
                    transaction.execute(
                        "INSERT INTO jobs (
                            id, status, workflow_json, created_at, started_at, completed_at,
                            progress_json, error, params_json, workflow_name, workflow_source,
                            rerun_of_job_id, updated_at, idempotency_key, request_fingerprint,
                            cancel_requested_at, cancel_reason
                         ) VALUES (
                            ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                            ?16, ?17
                         )",
                        params![
                            row.id,
                            STATUS_ADMITTING,
                            row.workflow_json,
                            row.created_at.to_rfc3339(),
                            row.started_at.map(|value| value.to_rfc3339()),
                            row.completed_at.map(|value| value.to_rfc3339()),
                            row.progress_json,
                            row.error,
                            row.params_json,
                            row.workflow_name,
                            row.workflow_source,
                            row.rerun_of_job_id,
                            chrono::Utc::now().to_rfc3339(),
                            key,
                            fingerprint,
                            row.cancel_requested_at.map(|value| value.to_rfc3339()),
                            row.cancel_reason.map(cancel_reason_to_str),
                        ],
                    )?;
                    IdempotentJobClaim::Created
                }
                IdempotentJobLookup::InFlight => IdempotentJobClaim::InFlight,
                IdempotentJobLookup::Replayed(existing) => IdempotentJobClaim::Replayed(existing),
                IdempotentJobLookup::Conflict => IdempotentJobClaim::Conflict,
                IdempotentJobLookup::Cancelled => IdempotentJobClaim::Cancelled,
            };
            transaction.commit()?;
            Ok(outcome)
        })
        .with_context(|| "failed to claim durable idempotent job submission")
    }

    /// Cancels a submission by its key: answers the job a run with `key`
    /// created if `accepted` says it was accepted, and otherwise records the
    /// key so a run with it, however late, creates no job. Callers hold the
    /// key's lock, so no run with the key is being admitted meanwhile.
    ///
    /// `accepted` runs under the connection lock; it may take the admission
    /// lock and read the job map, which nothing holds across `jobs.db` I/O.
    pub(crate) fn cancel_idempotency_key(
        &self,
        key: &str,
        accepted: impl FnOnce(&str) -> bool,
    ) -> Result<IdempotencyKeyCancellation> {
        self.with_connection(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let existing = Self::load_idempotency_mapping(&transaction, key)?
                .filter(|existing| existing.status != STATUS_ADMITTING && accepted(&existing.id));
            if let Some(existing) = existing {
                let status = parse_status(&existing.status)
                    .ok_or_else(|| anyhow!("persisted idempotency job has invalid status"))?;
                return Ok(IdempotencyKeyCancellation::Accepted(CreateJobResponse {
                    id: existing.id,
                    status: status.into(),
                    created_at: parse_timestamp(&existing.created_at)?,
                }));
            }
            Self::fence_idempotency_key(&transaction, key, Utc::now())?;
            transaction.commit()?;
            Ok(IdempotencyKeyCancellation::Fenced)
        })
        .with_context(|| "failed to cancel idempotency key")
    }

    /// Records that no run with `key` may create a job, as of `now`. Fencing
    /// a fenced key again restarts its [`CANCELLED_KEY_DAYS`], so a fresh
    /// cancel is not pruned at the next start for an old one's age.
    pub(super) fn fence_idempotency_key(
        connection: &rusqlite::Connection,
        key: &str,
        now: DateTime<Utc>,
    ) -> rusqlite::Result<()> {
        connection.execute(
            "INSERT INTO cancelled_idempotency_keys (idempotency_key, cancelled_at)
             VALUES (?1, ?2)
             ON CONFLICT(idempotency_key) DO UPDATE SET cancelled_at = excluded.cancelled_at",
            params![key, cancelled_key_time(now)],
        )?;
        Ok(())
    }

    /// Forgets keys cancelled more than [`CANCELLED_KEY_DAYS`] before `now`.
    pub(super) fn prune_cancelled_idempotency_keys(
        connection: &rusqlite::Connection,
        now: DateTime<Utc>,
    ) -> rusqlite::Result<usize> {
        connection.execute(
            "DELETE FROM cancelled_idempotency_keys WHERE cancelled_at < ?1",
            params![cancelled_key_time(
                now - TimeDelta::days(CANCELLED_KEY_DAYS)
            )],
        )
    }

    /// The idempotency key of job `job_id`'s row, if it has one.
    pub(super) fn idempotency_key_of(
        connection: &rusqlite::Connection,
        job_id: &str,
    ) -> rusqlite::Result<Option<String>> {
        Ok(connection
            .query_row(
                "SELECT idempotency_key FROM jobs WHERE id = ?1",
                params![job_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten())
    }

    fn key_cancelled(connection: &rusqlite::Connection, key: &str) -> rusqlite::Result<bool> {
        connection.query_row(
            "SELECT EXISTS (SELECT 1 FROM cancelled_idempotency_keys WHERE idempotency_key = ?1)",
            params![key],
            |row| row.get(0),
        )
    }

    fn load_idempotency_mapping(
        connection: &rusqlite::Connection,
        key: &str,
    ) -> rusqlite::Result<Option<PersistedIdempotencyMapping>> {
        connection
            .query_row(
                "SELECT id, status, created_at, request_fingerprint, workflow_name, params_json
                 FROM jobs WHERE idempotency_key = ?1",
                params![key],
                |row| {
                    Ok(PersistedIdempotencyMapping {
                        id: row.get(0)?,
                        status: row.get(1)?,
                        created_at: row.get(2)?,
                        fingerprint: row.get(3)?,
                        workflow_name: row.get(4)?,
                        params_json: row.get(5)?,
                    })
                },
            )
            .optional()
    }

    fn classify_idempotency_mapping(
        existing: Option<PersistedIdempotencyMapping>,
        fingerprint: &str,
    ) -> Result<IdempotentJobLookup> {
        let Some(existing) = existing else {
            return Ok(IdempotentJobLookup::Missing);
        };
        let stored_fingerprint = existing
            .fingerprint
            .ok_or_else(|| anyhow!("persisted idempotency mapping is missing its fingerprint"))?;
        let fingerprint_matches = if stored_fingerprint == fingerprint {
            true
        } else {
            let persisted_params = existing
                .params_json
                .as_deref()
                .map(serde_json::from_str::<HashMap<String, serde_json::Value>>)
                .transpose()
                .with_context(|| "persisted idempotency job has invalid params")?;
            RequestFingerprint::for_run(&existing.workflow_name, persisted_params.as_ref())?
                .as_str()
                == fingerprint
        };
        if !fingerprint_matches {
            return Ok(IdempotentJobLookup::Conflict);
        }
        if existing.status == STATUS_ADMITTING {
            return Ok(IdempotentJobLookup::InFlight);
        }
        let status = parse_status(&existing.status)
            .ok_or_else(|| anyhow!("persisted idempotency job has invalid status"))?;
        Ok(IdempotentJobLookup::Replayed(CreateJobResponse {
            id: existing.id,
            status: status.into(),
            created_at: parse_timestamp(&existing.created_at)?,
        }))
    }

    /// Runs inside the schema migration's transaction.
    pub(super) fn migrate_idempotency_schema(
        transaction: &rusqlite::Transaction<'_>,
    ) -> Result<()> {
        let mut statement = transaction.prepare("PRAGMA table_info(jobs)")?;
        let columns = statement
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);

        if !columns.iter().any(|column| column == "idempotency_key") {
            transaction.execute("ALTER TABLE jobs ADD COLUMN idempotency_key TEXT", [])?;
        }
        if !columns.iter().any(|column| column == "request_fingerprint") {
            transaction.execute("ALTER TABLE jobs ADD COLUMN request_fingerprint TEXT", [])?;
        }

        let incomplete: i64 = transaction.query_row(
            "SELECT COUNT(*) FROM jobs
             WHERE (idempotency_key IS NULL) <> (request_fingerprint IS NULL)",
            [],
            |row| row.get(0),
        )?;
        if incomplete > 0 {
            return Err(anyhow!("incomplete persisted idempotency mapping"));
        }

        transaction
            .execute(
                "CREATE UNIQUE INDEX IF NOT EXISTS idx_jobs_idempotency_key
                 ON jobs(idempotency_key) WHERE idempotency_key IS NOT NULL",
                [],
            )
            .with_context(|| "failed to enforce unique idempotency key")?;
        Ok(())
    }
}

/// One fixed-width UTC format, so `cancelled_at` values compare as text.
fn cancelled_key_time(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Micros, true)
}
