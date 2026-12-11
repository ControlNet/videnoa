use chrono::{DateTime, Utc};

use crate::domain::TaskId;
use crate::persistence::{WorkerHealthUpdate, WorkerRecord};
use crate::remote::VidenoaClientError;
use crate::workers::{WorkerRegistry, WorkerRegistryError, AUTHENTICATION_FAILED};

use super::{Reconciler, RecoveryError, RecoveryReport, StagePermit};

const HEALTH_RETRY_EXHAUSTED: &str = "worker health recovery retry bound exhausted";

impl Reconciler {
    /// Defers a task after its worker failed a request with a reply that is
    /// no evidence about the task's job. Transient faults keep the per-task
    /// cooldown, and Controller-local faults stay errors.
    pub(super) async fn defer_remote(
        &self,
        worker: &WorkerRecord,
        task_id: TaskId,
        error: VidenoaClientError,
        now: DateTime<Utc>,
        stage: &StagePermit,
        report: &mut RecoveryReport,
    ) -> Result<(), RecoveryError> {
        match error {
            VidenoaClientError::LocalIo
            | VidenoaClientError::InvalidFilePath
            | VidenoaClientError::EndpointUrl => Err(error.into()),
            error if error.is_transient() => Err(error.into()),
            error if error.is_worker_level() => {
                tracing::warn!(worker_id = %worker.id, %task_id, %error, "Worker rejected a request; task deferred");
                self.defer_for_worker(worker, task_id, &error, now, stage, report)
                    .await
            }
            // A rejection of a request about this task's job, such as a 400
            // or 409 on the job's own URL: only this task waits.
            error => {
                tracing::warn!(worker_id = %worker.id, %task_id, %error, "Worker rejected a request about one task; task deferred");
                report.defer(task_id);
                Ok(())
            }
        }
    }

    /// Defers a task because its worker, not the task, is failing: rejected
    /// credentials block the worker, anything else backs it off.
    pub(super) async fn defer_for_worker(
        &self,
        worker: &WorkerRecord,
        task_id: TaskId,
        error: &VidenoaClientError,
        now: DateTime<Utc>,
        stage: &StagePermit,
        report: &mut RecoveryReport,
    ) -> Result<(), RecoveryError> {
        if error.is_authentication() {
            if !worker.online
                && worker.next_health_check_at.is_none()
                && worker.health_retry_count > 0
                && worker.last_error.as_deref() == Some(AUTHENTICATION_FAILED)
            {
                report.defer(task_id);
                return Ok(());
            }
            // Like the health service: offline with no next check, so the
            // worker's tasks wait until a probe sees the credentials work.
            let update = offline(
                worker,
                worker.health_retry_count.max(1),
                None,
                AUTHENTICATION_FAILED,
                now,
            );
            self.refresh_worker(update, task_id, stage, report).await
        } else {
            self.defer_worker(worker, task_id, now, stage, report).await
        }
    }

    pub(super) async fn defer_worker(
        &self,
        worker: &WorkerRecord,
        task_id: TaskId,
        now: DateTime<Utc>,
        stage: &StagePermit,
        report: &mut RecoveryReport,
    ) -> Result<(), RecoveryError> {
        let (health_initial, health_maximum, health_max_attempts) = self.config.health_retry();
        let after = |delay: std::time::Duration| {
            now.checked_add_signed(
                chrono::Duration::from_std(delay).map_err(|_| RecoveryError::HealthDelayRange)?,
            )
            .ok_or(RecoveryError::HealthDelayRange)
        };
        if worker.health_retry_count >= health_max_attempts {
            // The health service probes an enabled worker that has no
            // deadline. Anything else keeps a deadline, so its tasks are
            // neither retried every second nor deferred forever.
            if worker
                .next_health_check_at
                .map_or(worker.enabled, |deadline| deadline > now)
            {
                report.defer(task_id);
                return Ok(());
            }
            let update = offline(
                worker,
                worker.health_retry_count,
                Some(after(health_maximum)?),
                HEALTH_RETRY_EXHAUSTED,
                now,
            );
            return self.refresh_worker(update, task_id, stage, report).await;
        }
        let retry_count = worker.health_retry_count + 1;
        let exhausted = retry_count >= health_max_attempts;
        let exponent = worker.health_retry_count;
        let multiplier = 1_u32.checked_shl(exponent).unwrap_or(u32::MAX);
        let delay = health_initial
            .saturating_mul(multiplier)
            .min(health_maximum);
        // The health service never probes a disabled worker, so only the
        // deadline brings its tasks back to a health check.
        let next_health_check_at = match (exhausted, worker.enabled) {
            (false, _) => Some(after(delay)?),
            (true, true) => None,
            (true, false) => Some(after(health_maximum)?),
        };
        let last_error = if exhausted {
            HEALTH_RETRY_EXHAUSTED
        } else {
            "worker health check failed during recovery"
        };
        let update = offline(worker, retry_count, next_health_check_at, last_error, now);
        self.refresh_worker(update, task_id, stage, report).await
    }

    /// Clears the outage of a disabled worker that answered a task's health
    /// check. The health service never probes a disabled worker, so without
    /// this its failures would keep counting while it drains. Rejected
    /// credentials stay blocked: the public health route proves nothing
    /// about them.
    pub(super) async fn recover_disabled_worker(
        &self,
        worker: WorkerRecord,
        now: DateTime<Utc>,
        stage: &StagePermit,
    ) -> Result<WorkerRecord, RecoveryError> {
        if worker.enabled
            || (worker.online && worker.health_retry_count == 0)
            || worker.last_error.as_deref() == Some(AUTHENTICATION_FAILED)
        {
            return Ok(worker);
        }
        let update = WorkerHealthUpdate {
            id: worker.id,
            expected_version: worker.version,
            online: true,
            capabilities: worker.capabilities.clone(),
            last_seen_at: Some(now),
            health_retry_count: 0,
            next_health_check_at: None,
            last_error: None,
            updated_at: now,
        };
        let _write = stage.begin_write();
        match WorkerRegistry::new(self.store.clone())
            .refresh_health(update)
            .await
        {
            Ok(record) => Ok(record),
            // A concurrent edit wins; the next pass sees it.
            Err(WorkerRegistryError::Conflict) => Ok(worker),
            Err(error) => Err(error.into()),
        }
    }

    async fn refresh_worker(
        &self,
        update: WorkerHealthUpdate,
        task_id: TaskId,
        stage: &StagePermit,
        report: &mut RecoveryReport,
    ) -> Result<(), RecoveryError> {
        let worker_id = update.id;
        let _write = stage.begin_write();
        let result = WorkerRegistry::new(self.store.clone())
            .refresh_health(update)
            .await;
        match result {
            Ok(_) => {}
            Err(WorkerRegistryError::Conflict) => {
                // A concurrent edit or health probe superseded this worker snapshot.
                // Preserve the newer record and retry the task with fresh state.
                tracing::debug!(%worker_id, %task_id, "Worker changed during recovery health update; task deferred");
            }
            Err(error) => return Err(error.into()),
        }
        report.defer(task_id);
        Ok(())
    }
}

fn offline(
    worker: &WorkerRecord,
    health_retry_count: u32,
    next_health_check_at: Option<DateTime<Utc>>,
    last_error: &str,
    now: DateTime<Utc>,
) -> WorkerHealthUpdate {
    WorkerHealthUpdate {
        id: worker.id,
        expected_version: worker.version,
        online: false,
        capabilities: worker.capabilities.clone(),
        last_seen_at: worker.last_seen_at,
        health_retry_count,
        next_health_check_at,
        last_error: Some(last_error.to_owned()),
        updated_at: now,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use chrono::Utc;

    use crate::config::PathConfig;
    use crate::domain::{ComputeSlots, TaskId, WorkerApiUrl, WorkerId, WorkerName};
    use crate::paths::PathCapabilities;
    use crate::persistence::{
        ChangeObserver, Database, DatabaseOptions, DurableChange, NewWorker, Store,
    };
    use crate::recovery::{Reconciler, RecoveryConfig, RecoveryReport, ShutdownCoordinator};
    use crate::remote::{PayloadLimits, RemoteTimeouts, VidenoaClientError};
    use crate::workers::AUTHENTICATION_FAILED;

    async fn setup_reconciler(
        worker_notifications: Arc<AtomicUsize>,
    ) -> (
        tempfile::TempDir,
        Store,
        WorkerId,
        ShutdownCoordinator,
        Reconciler,
    ) {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let input_root = dir.path().join("input");
        let output_root = dir.path().join("output");
        let data_root = dir.path().join("data");
        let temp_root = dir.path().join("temp");
        for path in [&input_root, &output_root, &data_root, &temp_root] {
            std::fs::create_dir_all(path).expect("create root");
        }
        let database = Database::open(DatabaseOptions::new(data_root.join("controller.sqlite3")))
            .await
            .expect("open db");
        let store = Store::new(database);
        store.observe_changes(ChangeObserver::new(move |change| {
            if matches!(change, DurableChange::Worker(_)) {
                worker_notifications.fetch_add(1, Ordering::SeqCst);
            }
        }));
        let worker_id = WorkerId::random();
        store
            .insert_worker(&NewWorker {
                password: None,
                id: worker_id,
                name: WorkerName::new("auth-blocked"),
                api_url: WorkerApiUrl::parse("http://127.0.0.1:9/").expect("url"),
                enabled: true,
                online: true,
                compute_slots: ComputeSlots::try_from(1_u64).expect("slots"),
                created_at: Utc::now(),
            })
            .await
            .expect("insert worker");
        let paths = PathCapabilities::open(&PathConfig {
            input_roots: vec![input_root],
            output_roots: vec![output_root],
            data_root,
            temp_root,
        })
        .expect("paths");
        let shutdown = ShutdownCoordinator::new();
        let reconciler = Reconciler::new(
            store.clone(),
            RecoveryConfig::new(
                paths,
                RemoteTimeouts::new(
                    Duration::from_secs(5),
                    Duration::from_secs(5),
                    Duration::from_secs(5),
                )
                .expect("timeouts"),
                PayloadLimits::new(1024, 512).expect("limits"),
                Duration::from_secs(1),
                Duration::from_secs(10),
                3,
            ),
            shutdown.clone(),
        );
        (dir, store, worker_id, shutdown, reconciler)
    }

    #[tokio::test]
    async fn defer_for_worker_does_not_rewrite_already_auth_blocked_worker() {
        let worker_notifications = Arc::new(AtomicUsize::new(0));
        let (_dir, store, worker_id, shutdown, reconciler) =
            setup_reconciler(Arc::clone(&worker_notifications)).await;
        let now = Utc::now();
        let stage = shutdown.begin_stage().expect("stage");
        let auth_error = VidenoaClientError::ClientStatus {
            status: 401,
            reason: None,
            code: None,
        };

        let initial_worker = store
            .worker(worker_id)
            .await
            .expect("worker")
            .expect("some");
        let mut first_report = RecoveryReport::default();
        reconciler
            .defer_for_worker(
                &initial_worker,
                TaskId::random(),
                &auth_error,
                now,
                &stage,
                &mut first_report,
            )
            .await
            .expect("first defer");
        let blocked = store
            .worker(worker_id)
            .await
            .expect("worker")
            .expect("some");
        assert!(!blocked.online);
        assert!(blocked.next_health_check_at.is_none());
        assert_eq!(blocked.health_retry_count, 1);
        assert_eq!(blocked.last_error.as_deref(), Some(AUTHENTICATION_FAILED));
        assert_eq!(worker_notifications.load(Ordering::SeqCst), 1);

        let second_task = TaskId::random();
        let mut second_report = RecoveryReport::default();
        reconciler
            .defer_for_worker(
                &blocked,
                second_task,
                &auth_error,
                now,
                &stage,
                &mut second_report,
            )
            .await
            .expect("second defer");

        assert!(second_report
            .deferred()
            .iter()
            .any(|entry| entry.task_id == second_task));
        let after = store
            .worker(worker_id)
            .await
            .expect("worker")
            .expect("some");
        assert_eq!(after.version, blocked.version);
        assert_eq!(worker_notifications.load(Ordering::SeqCst), 1);
    }
}
