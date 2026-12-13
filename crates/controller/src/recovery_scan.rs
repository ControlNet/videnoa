use std::collections::{HashMap, HashSet};

use chrono::Utc;
use tokio::sync::broadcast;
use tokio::task::JoinSet;
use tokio::time::{sleep_until, Instant};

use crate::domain::{TaskId, TaskStatus};

use super::{advance_task, OrchestrationError, Orchestrator, StageError, StageOutcome};

/// Most task stages run at once. Each holds a worker client and makes
/// remote requests, so a large backlog is worked through in bounded waves.
const MAX_ACTIVE_STAGES: usize = 64;

impl Orchestrator {
    /// Advances durable task state until shutdown intake closes.
    ///
    /// # Errors
    /// Returns when durable scheduling cannot be scanned or a stage task panics.
    pub async fn run(mut self) -> Result<(), OrchestrationError> {
        tracing::info!("Task orchestration started; reconciling persisted tasks");
        // No stage runs yet, so leftovers of finished tasks can go safely.
        if let Err(error) = self.transfers.release_unneeded_workspaces().await {
            tracing::warn!(%error, "Task temporary files were not swept");
        }
        let cancellation = self.shutdown.cancellation_token();
        let mut stages = JoinSet::new();
        let mut active = HashSet::new();
        let mut not_before = HashMap::new();
        self.fill(&mut stages, &mut active, &not_before).await?;
        let mut next_scan = Instant::now() + self.poll_interval;

        loop {
            let deadline = next_wakeup(next_scan, not_before.values().copied());
            tokio::select! {
                () = cancellation.cancelled() => break,
                received = self.wakeups.recv() => {
                    if matches!(received, Err(broadcast::error::RecvError::Closed)) {
                        break;
                    }
                    self.fill(&mut stages, &mut active, &not_before).await?;
                }
                () = sleep_until(deadline) => {
                    let now = Instant::now();
                    not_before.retain(|_, deadline| *deadline > now);
                    next_scan = now + self.poll_interval;
                    self.fill(&mut stages, &mut active, &not_before).await?;
                }
                joined = stages.join_next(), if !stages.is_empty() => {
                    let Some(joined) = joined else {
                        continue;
                    };
                    let outcome = joined?;
                    active.remove(&outcome.task_id);
                    let defer = match outcome.result {
                        Ok(defer) => defer,
                        Err(error) if error.retryable() => {
                            tracing::debug!(task_id = %outcome.task_id, error = %error, "Task advance deferred");
                            true
                        },
                        Err(StageError::Recovery(error)) => return Err(error.into()),
                        Err(StageError::Transfer(error)) => return Err(error.into()),
                    };
                    if defer {
                        not_before.insert(outcome.task_id, Instant::now() + self.poll_interval);
                    } else {
                        self.fill(&mut stages, &mut active, &not_before).await?;
                    }
                }
            }
        }
        stages.abort_all();
        while let Some(joined) = stages.join_next().await {
            if let Err(error) = joined {
                if !error.is_cancelled() {
                    return Err(error.into());
                }
            }
        }
        Ok(())
    }

    async fn fill(
        &self,
        stages: &mut JoinSet<StageOutcome>,
        active: &mut HashSet<TaskId>,
        not_before: &HashMap<TaskId, Instant>,
    ) -> Result<(), OrchestrationError> {
        while self.scheduler.reserve_next(Utc::now()).await?.is_some() {}
        let now = Utc::now();
        let Some(mut scan) = self.store.begin_recovery_scan().await? else {
            return Ok(());
        };
        let mut seen = HashSet::new();
        loop {
            let tasks = self
                .store
                .recovery_tasks(&scan, self.recovery_page_size)
                .await?;
            let Some(last) = tasks.last() else {
                break;
            };
            scan.advance(last);
            for task in tasks {
                let local_first = task.cancel_requested_at.is_none()
                    && matches!(task.status, TaskStatus::Verifying | TaskStatus::Publishing);
                if !seen.insert(task.id)
                    || task.status == TaskStatus::Queued
                    || active.contains(&task.id)
                    || not_before.contains_key(&task.id)
                    || (!local_first && self.worker_health_deferred(task.worker_id, now).await?)
                {
                    continue;
                }
                // The rest wait for a stage to finish; the next fill finds them.
                if stages.len() >= MAX_ACTIVE_STAGES {
                    return Ok(());
                }
                let Some(stage) = self.shutdown.begin_stage() else {
                    continue;
                };
                active.insert(task.id);
                let reconciler = self.reconciler.clone();
                let transfers = self.transfers.clone();
                stages.spawn(advance_task(task.id, reconciler, transfers, stage));
            }
        }
        Ok(())
    }

    async fn worker_health_deferred(
        &self,
        worker_id: Option<crate::domain::WorkerId>,
        now: chrono::DateTime<Utc>,
    ) -> Result<bool, crate::persistence::PersistenceError> {
        let Some(worker_id) = worker_id else {
            return Ok(false);
        };
        let Some(worker) = self.store.worker(worker_id).await? else {
            return Ok(false);
        };
        Ok(!worker.online
            && match worker.next_health_check_at {
                Some(deadline) => deadline > now,
                None => worker.health_retry_count > 0,
            })
    }
}

fn next_wakeup(next_scan: Instant, deadlines: impl Iterator<Item = Instant>) -> Instant {
    deadlines
        .min()
        .map_or(next_scan, |deadline| deadline.min(next_scan))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_loop::DEFAULT_POLL_INTERVAL;

    #[tokio::test(start_paused = true)]
    async fn completed_poll_wakes_at_one_second_deadline_without_extra_scan_delay() {
        let start = Instant::now();
        let first_scan = start + DEFAULT_POLL_INTERVAL;
        // A response arriving just after the scan must not wait for the next two ticks.
        tokio::time::advance(std::time::Duration::from_millis(100)).await;
        let due = Instant::now() + DEFAULT_POLL_INTERVAL;
        assert_eq!(due - start, std::time::Duration::from_millis(1100));
        sleep_until(next_wakeup(first_scan, [due].into_iter())).await;
        assert_eq!(Instant::now(), first_scan);
        let second_scan = Instant::now() + DEFAULT_POLL_INTERVAL;
        sleep_until(next_wakeup(second_scan, [due].into_iter())).await;
        assert_eq!(Instant::now(), due);
    }

    #[test]
    fn idle_scan_and_earliest_task_deadline_are_bounded() {
        let now = Instant::now();
        let scan = now + DEFAULT_POLL_INTERVAL;
        assert_eq!(next_wakeup(scan, std::iter::empty()), scan);
        let early = now + std::time::Duration::from_millis(200);
        assert_eq!(next_wakeup(scan, [scan, early, now].into_iter()), now);
        assert_eq!(next_wakeup(scan, [scan, early].into_iter()), early);
    }

    struct ScanFixture {
        _dir: tempfile::TempDir,
        store: crate::persistence::Store,
        orchestrator: Orchestrator,
        input_root: std::path::PathBuf,
        output_root: std::path::PathBuf,
        temp_root: std::path::PathBuf,
    }

    async fn setup_scan_fixture() -> ScanFixture {
        use crate::config::{ControllerConfig, PathConfig};
        use crate::operations::EventHub;
        use crate::paths::PathCapabilities;
        use crate::persistence::{Database, DatabaseOptions, Store};
        use crate::recovery::{Reconciler, RecoveryConfig, ShutdownCoordinator};
        use crate::remote::{PayloadLimits, RemoteTimeouts};
        use crate::scheduler::{Scheduler, TransferConfig, TransferExecutor, TransferResources};

        let dir = tempfile::TempDir::new().expect("tempdir");
        let input_root = dir.path().join("input");
        let output_root = dir.path().join("output");
        let data_root = dir.path().join("data");
        let temp_root = data_root.join("temp");
        for path in [&input_root, &output_root, &data_root, &temp_root] {
            std::fs::create_dir_all(path).expect("create root");
        }
        let path_config = PathConfig {
            input_roots: vec![input_root.clone()],
            output_roots: vec![output_root.clone()],
            data_root: data_root.clone(),
            temp_root: temp_root.clone(),
        };
        let config = ControllerConfig {
            paths: path_config.clone(),
            ..ControllerConfig::default()
        };
        let database = Database::open(DatabaseOptions::new(data_root.join("controller.sqlite3")))
            .await
            .expect("open db");
        let store = Store::new(database);
        store.config_manager().initialize(config.clone(), None);
        let paths = PathCapabilities::open(&path_config).expect("paths");
        let scheduler = Scheduler::load(store.clone()).expect("scheduler");
        let shutdown = ShutdownCoordinator::new();
        let events = EventHub::new();
        let limits = PayloadLimits::new(1024 * 1024, 4096).expect("limits");
        let timeouts = RemoteTimeouts::new(
            config.timeouts.health,
            config.timeouts.poll,
            config.timeouts.transfer,
        )
        .expect("timeouts");
        let transfers = TransferExecutor::new(
            TransferResources {
                store: store.clone(),
                paths: paths.clone(),
                coordinator: scheduler.transfers().clone(),
            },
            TransferConfig {
                payload_limits: limits,
                runtime_settings: scheduler.runtime_settings().clone(),
            },
        );
        let reconciler = Reconciler::new(
            store.clone(),
            RecoveryConfig::new(
                paths,
                timeouts,
                limits,
                config.retry.initial,
                config.retry.maximum,
                config.retry.max_attempts.get(),
            ),
            shutdown.clone(),
        );
        let orchestrator = Orchestrator::new(
            store.clone(),
            scheduler,
            reconciler,
            transfers,
            shutdown,
            &events,
        );
        ScanFixture {
            _dir: dir,
            store,
            orchestrator,
            input_root,
            output_root,
            temp_root,
        }
    }

    async fn seed_online_worker(
        store: &crate::persistence::Store,
        now: chrono::DateTime<Utc>,
    ) -> crate::domain::WorkerId {
        use crate::domain::{
            ComputeSlots, WorkerApiUrl, WorkerCapabilities, WorkerId, WorkerName, WorkflowKind,
            WorkflowName, WorkflowSummary,
        };
        use crate::persistence::{NewWorker, WorkerHealthUpdate};

        let worker_id = WorkerId::random();
        store
            .insert_worker(&NewWorker {
                password: None,
                id: worker_id,
                name: WorkerName::new("auth-blocked-worker"),
                api_url: WorkerApiUrl::parse("http://127.0.0.1:9/").expect("url"),
                enabled: true,
                online: true,
                compute_slots: ComputeSlots::try_from(4_u64).expect("compute slots"),
                created_at: now,
            })
            .await
            .expect("insert worker");
        store
            .update_worker_health(&WorkerHealthUpdate {
                id: worker_id,
                expected_version: 0,
                online: true,
                capabilities: WorkerCapabilities {
                    workflows: vec![WorkflowSummary {
                        name: WorkflowName::new("anime-upscale"),
                        kind: WorkflowKind::Workflow,
                    }],
                    invalid_workflows: Vec::new(),
                    refreshed_at: Some(now),
                },
                last_seen_at: Some(now),
                health_retry_count: 0,
                next_health_check_at: None,
                last_error: None,
                updated_at: now,
            })
            .await
            .expect("online worker");
        worker_id
    }

    async fn auth_block_worker(
        store: &crate::persistence::Store,
        worker_id: crate::domain::WorkerId,
        now: chrono::DateTime<Utc>,
    ) {
        use crate::domain::WorkerCapabilities;
        use crate::persistence::WorkerHealthUpdate;
        use crate::workers::AUTHENTICATION_FAILED;

        store
            .update_worker_health(&WorkerHealthUpdate {
                id: worker_id,
                expected_version: 1,
                online: false,
                capabilities: WorkerCapabilities {
                    workflows: Vec::new(),
                    invalid_workflows: Vec::new(),
                    refreshed_at: None,
                },
                last_seen_at: None,
                health_retry_count: 1,
                next_health_check_at: None,
                last_error: Some(AUTHENTICATION_FAILED.to_owned()),
                updated_at: now,
            })
            .await
            .expect("auth-block worker");
    }

    fn write_verified_artifact(
        temp_root: &std::path::Path,
        task_id: TaskId,
        payload: &[u8],
        digest: crate::persistence::Sha256Digest,
    ) {
        let size = u64::try_from(payload.len()).expect("len");
        let ws = temp_root.join(task_id.to_string());
        std::fs::create_dir_all(&ws).expect("ws");
        std::fs::write(ws.join("output.mp4.verified"), payload).expect("verified");
        let mut ev = [0_u8; 40];
        ev[..8].copy_from_slice(&size.to_be_bytes());
        ev[8..].copy_from_slice(digest.as_bytes());
        std::fs::write(ws.join("output.mp4.verified.evidence"), ev).expect("evidence");
    }

    async fn advance_scan_task(
        store: &crate::persistence::Store,
        task_id: TaskId,
        attempt_id: crate::domain::AttemptId,
        target_status: TaskStatus,
        size: u64,
        digest: crate::persistence::Sha256Digest,
    ) {
        use crate::domain::{RemoteJobId, RemotePath};
        use crate::lifecycle::{
            AdvanceCommand, DownloadEvidence, LifecycleService, PublicationIntent,
            SubmissionEvidence, UploadEvidence,
        };

        let now = Utc::now();
        let service = LifecycleService::new(store.clone());
        let mut commands = vec![
            AdvanceCommand::StartUpload,
            AdvanceCommand::FinishUpload(UploadEvidence {
                remote_input_path: RemotePath::new("task/input.mkv"),
                remote_output_path: RemotePath::new("task/output.mp4"),
            }),
            AdvanceCommand::StartSubmission,
            AdvanceCommand::PersistSubmission(SubmissionEvidence {
                remote_job_id: RemoteJobId::random(),
                remote_input_path: RemotePath::new("task/input.mkv"),
                remote_output_path: RemotePath::new("task/output.mp4"),
            }),
            AdvanceCommand::FinishProcessing,
            AdvanceCommand::StartDownload,
            AdvanceCommand::FinishDownload(DownloadEvidence {
                size,
                sha256: digest,
            }),
        ];
        if matches!(
            target_status,
            TaskStatus::Publishing | TaskStatus::RemoteCleanup
        ) {
            commands.push(AdvanceCommand::FinishVerification(
                PublicationIntent::direct(),
            ));
        }
        if target_status == TaskStatus::RemoteCleanup {
            commands.push(AdvanceCommand::FinishPublication);
        }
        for cmd in commands {
            let task = store.task(task_id).await.expect("task").expect("some");
            let attempt = store
                .attempt(attempt_id)
                .await
                .expect("attempt")
                .expect("some");
            service
                .advance(&task, &attempt, cmd, now)
                .await
                .expect("advance");
        }
    }

    async fn seed_scan_task(
        fixture: &ScanFixture,
        worker_id: crate::domain::WorkerId,
        name: &str,
        target_status: TaskStatus,
        cancel: bool,
        payload: &[u8],
    ) -> (TaskId, std::path::PathBuf) {
        use sha2::{Digest, Sha256};

        use crate::domain::{
            AttemptId, InputExtension, InputPath, OutputExtension, OutputPath, SubmissionKey,
            TaskSource, WorkflowName,
        };
        use crate::lifecycle::LifecycleService;
        use crate::persistence::{
            InputContentIdentity, InputIdentity, NewTask, Reservation, Sha256Digest,
        };

        let now = Utc::now();
        let digest = Sha256Digest::new(Sha256::digest(payload).into());
        let size = u64::try_from(payload.len()).expect("len");
        let service = LifecycleService::new(fixture.store.clone());
        let task_id = TaskId::random();
        let input_path = fixture.input_root.join(format!("{name}.mkv"));
        std::fs::write(&input_path, b"src").expect("write input");
        let output_path = fixture.output_root.join(format!("{name}.mp4"));
        fixture
            .store
            .insert_task(&NewTask {
                id: task_id,
                request: crate::domain::TaskCreateRequest {
                    input_path: InputPath::new(input_path.to_string_lossy().into_owned()),
                    output_path: OutputPath::new(output_path.to_string_lossy().into_owned()),
                    workflow: WorkflowName::new("anime-upscale"),
                    priority: 0,
                    source: TaskSource::Api,
                    source_reference: None,
                },
                input_extension: InputExtension::new("mkv"),
                output_extension: OutputExtension::new("mp4"),
                input_size: 3,
                input_mtime: now,
                input_identity: InputIdentity::new([1; 16]),
                input_content_identity: InputContentIdentity::new([2; 16]),
                created_at: now,
            })
            .await
            .expect("insert task");
        let attempt_id = AttemptId::random();
        service
            .reserve(&Reservation {
                task_id,
                expected_task_version: 0,
                worker_id,
                attempt_id,
                submission_key: SubmissionKey::random(),
                reserved_at: now,
            })
            .await
            .expect("reserve");
        advance_scan_task(
            &fixture.store,
            task_id,
            attempt_id,
            target_status,
            size,
            digest,
        )
        .await;
        write_verified_artifact(&fixture.temp_root, task_id, payload, digest);
        if cancel {
            let task = fixture
                .store
                .task(task_id)
                .await
                .expect("task")
                .expect("some");
            let attempt = fixture
                .store
                .attempt(attempt_id)
                .await
                .expect("attempt")
                .expect("some");
            service
                .request_cancellation(&task, Some(&attempt), now)
                .await
                .expect("cancel");
        }
        (task_id, output_path)
    }

    #[tokio::test]
    async fn fill_dispatches_non_cancelled_verifying_and_publishing_on_auth_blocked_worker() {
        let fixture = setup_scan_fixture().await;
        let now = Utc::now();
        let worker_id = seed_online_worker(&fixture.store, now).await;
        let payload = b"verified-video-bytes";

        let (pub_id, pub_out) = seed_scan_task(
            &fixture,
            worker_id,
            "pub",
            TaskStatus::Publishing,
            false,
            payload,
        )
        .await;
        let (verify_id, verify_out) = seed_scan_task(
            &fixture,
            worker_id,
            "verify",
            TaskStatus::Verifying,
            false,
            payload,
        )
        .await;
        let (cleanup_id, _) = seed_scan_task(
            &fixture,
            worker_id,
            "cleanup",
            TaskStatus::RemoteCleanup,
            false,
            payload,
        )
        .await;
        let (cancelled_verify_id, _) = seed_scan_task(
            &fixture,
            worker_id,
            "cancelled-verify",
            TaskStatus::Verifying,
            true,
            payload,
        )
        .await;
        auth_block_worker(&fixture.store, worker_id, now).await;

        let mut stages = JoinSet::new();
        let mut active = HashSet::new();
        let not_before = HashMap::new();
        fixture
            .orchestrator
            .fill(&mut stages, &mut active, &not_before)
            .await
            .expect("fill");

        assert!(active.contains(&pub_id));
        assert!(active.contains(&verify_id));
        assert!(!active.contains(&cleanup_id));
        assert!(!active.contains(&cancelled_verify_id));

        while let Some(joined) = stages.join_next().await {
            let _ = joined.expect("join").result;
        }
        assert_eq!(std::fs::read(&pub_out).expect("published output"), payload);
        assert_eq!(
            std::fs::read(&verify_out).expect("verified+published output"),
            payload
        );
        assert_eq!(
            fixture
                .store
                .task(pub_id)
                .await
                .expect("pub")
                .expect("some")
                .status,
            TaskStatus::RemoteCleanup
        );
        assert_eq!(
            fixture
                .store
                .task(verify_id)
                .await
                .expect("verify")
                .expect("some")
                .status,
            TaskStatus::RemoteCleanup
        );
    }
}
