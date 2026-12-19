mod attempt;
mod batch_idempotency;
pub(crate) use batch_idempotency::{finish_batch, insert_batch_task, BatchAdmission, BatchReceipt};
mod attempt_query;
mod codec;
mod credential;
mod history_retention;
mod idempotency;
mod lifecycle_evidence;
mod lifecycle_retry;
mod lifecycle_status;
mod lifecycle_transition;
mod models;
mod processing_progress;
mod readiness;
mod reservation;
mod scheduler;
mod session;
#[path = "database.rs"]
mod sqlite;
mod status_sql;
#[path = "error.rs"]
mod storage_error;
mod submission_claim;
mod task;
mod task_mutation;
mod task_query;
mod task_row;
mod transfer_retry;
mod worker;
mod worker_query;
mod worker_registry;

pub use credential::PasswordHashRecord;
pub use models::{
    AttemptFailureUpdate, AttemptProgressUpdate, AttemptRecord, AttemptRemoteUpdate, AuthDigest,
    CasOutcome, IdempotencyRecord, InputContentIdentity, InputIdentity, NewSession, NewTask,
    NewWorker, PageResult, PolicyUpdate, PublicationUpdate, Reservation, ReservationOutcome,
    SchedulerCandidate, SessionRecord, SettingsRecord, SettingsUpdate, Sha256Digest,
    TaskFailureUpdate, TaskIngressOutcome, TaskProgressUpdate, TaskRecord, TaskRetryUpdate,
    UploadCandidateRecord, WorkerDeleteOutcome, WorkerHealthUpdate, WorkerIdentityConflict,
    WorkerRecord, WorkerUpdate, WorkerUpdateOutcome,
};
pub(crate) use models::{SubmissionClaim, SubmissionClaimOutcome, SubmissionOwner};
pub use sqlite::{Database, DatabaseOptions};
pub use storage_error::PersistenceError;

#[derive(Clone, Copy, Debug)]
pub(crate) enum DurableChange {
    Task(TaskId),
    Worker(WorkerId),
    WorkerDeleted,
    Settings,
}

#[derive(Clone)]
pub(crate) struct ChangeObserver(Arc<dyn Fn(DurableChange) + Send + Sync>);

impl ChangeObserver {
    pub(crate) fn new(observer: impl Fn(DurableChange) + Send + Sync + 'static) -> Self {
        Self(Arc::new(observer))
    }

    fn notify(&self, change: DurableChange) {
        (self.0)(change);
    }
}

impl fmt::Debug for ChangeObserver {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ChangeObserver")
    }
}

#[derive(Clone, Debug)]
pub struct Store {
    database: Database,
    changes: Arc<OnceLock<ChangeObserver>>,
    config: crate::config::ConfigManager,
}

impl Store {
    #[must_use]
    pub fn new(database: Database) -> Self {
        Self {
            database,
            changes: Arc::new(OnceLock::new()),
            config: crate::config::ConfigManager::default(),
        }
    }

    #[must_use]
    pub fn database(&self) -> &Database {
        &self.database
    }

    pub(crate) fn observe_changes(&self, observer: ChangeObserver) {
        let _ = self.changes.set(observer);
    }

    pub(crate) fn notify_change(&self, change: DurableChange) {
        if let Some(observer) = self.changes.get() {
            observer.notify(change);
        }
    }

    #[must_use]
    pub const fn config_manager(&self) -> &crate::config::ConfigManager {
        &self.config
    }

    pub(crate) fn submission_admission(&self) -> Arc<tokio::sync::RwLock<()>> {
        self.config.admission()
    }

    /// Counts one more Controller start, in the `version` column of the
    /// `controller_settings` row that stored settings before `controller.toml`
    /// did, and returns the new count.
    ///
    /// # Errors
    /// Returns an error when `SQLite` access fails.
    pub(crate) async fn next_settings_epoch(&self) -> Result<u64, PersistenceError> {
        let epoch: i64 = sqlx::query_scalar(
            "UPDATE controller_settings SET version = version + 1 WHERE id = 1 RETURNING version",
        )
        .fetch_one(self.database.pool())
        .await?;
        u64::try_from(epoch).map_err(|_| PersistenceError::CorruptValue {
            field: "controller_settings.version",
            value: epoch.to_string(),
        })
    }
}
use std::fmt;
use std::sync::{Arc, OnceLock};

use crate::domain::{TaskId, WorkerId};
