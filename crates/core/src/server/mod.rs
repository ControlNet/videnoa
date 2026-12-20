use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path as StdPath, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use anyhow::Result;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, RwLock, Semaphore};
use tokio_util::sync::CancellationToken;

#[cfg(debug_assertions)]
use tower_http::services::{ServeDir, ServeFile};
// Only debug builds serve the SPA from disk; this keeps Cargo's
// unused-dependency check quiet in release builds.
#[cfg(not(debug_assertions))]
use tower_http as _;
use tracing::{error, info, warn};
use uuid::Uuid;

pub mod auth;
pub(crate) mod files;
pub mod http_server;
mod idempotency;
pub mod iroh;
mod persistence;
mod preview;
mod preview_cache;
mod staged_outputs;

#[cfg(test)]
#[path = "tests/files/mod.rs"]
mod files_tests;

#[cfg(test)]
#[path = "tests/idempotency/mod.rs"]
mod idempotency_tests;

use crate::config::AppConfig;
use crate::debug_event::NodeDebugValueEvent;
use crate::descriptor::{all_node_descriptors, NodeDescriptor};
use crate::executor::SequentialExecutor;
use crate::graph::PipelineGraph;
use crate::jellyfin::{ItemQuery, JellyfinClient};
use crate::model_inspect::{self, ModelInspection};
use crate::model_registry::{ModelEntry, ModelRegistry};
use crate::node::WorkflowCancelled;
use crate::nodes::compile_context::{
    validate_video_workflow, BatchOutputClaims, VideoCompileContext,
};
use crate::nodes::encoder_availability::validate_workflow_encoders;
use crate::registry::{register_all_nodes, NodeRegistry};
use crate::streaming_executor::ProgressCallback;
use idempotency::{IdempotencyKey, RequestFingerprint};
use persistence::{
    IdempotencyKeyCancellation, IdempotentJobClaim, IdempotentJobLookup, JobsPersistence,
    PendingTerminalTransition,
};
/// A job's progress, as stored and as reported.
pub use videnoa_protocol::JobProgress as ProgressUpdate;
pub use videnoa_protocol::{
    CreateJobResponse, ErrorCode, ErrorResponse, HealthResponse, HealthStatus, JobResponse,
    PresetResponse, RunWorkflowRequest, WorkflowEntry, PROTOCOL_VERSION,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Preset {
    pub name: String,
    pub description: String,
    pub workflow: serde_json::Value,
}

#[derive(Clone)]
pub struct AppState {
    inner: Arc<AppStateInner>,
}

#[cfg(test)]
type AfterTerminalPersistHook = Arc<dyn Fn(&str) + Send + Sync>;

struct AppStateInner {
    iroh: iroh::Runtime,
    settings_lock: tokio::sync::Mutex<()>,
    job_delete_lock: tokio::sync::Mutex<()>,
    idempotency_key_locks: DashMap<String, Arc<tokio::sync::Mutex<()>>>,
    auth: std::result::Result<auth::AuthService, String>,
    jobs: DashMap<String, Job>,
    /// The output claims of the batch each unfinished `POST /api/batch` job
    /// belongs to; see [`BatchOutputClaims`].
    batch_outputs: DashMap<String, Arc<BatchOutputClaims>>,
    jobs_persistence: std::result::Result<JobsPersistence, String>,
    gpu_semaphore: Arc<Semaphore>,
    node_registry: NodeRegistry,
    /// Models loaded at startup. Nothing serves them any more: `/api/models`
    /// discovers from `models_dir` live. Kept so `AppState::new` keeps its
    /// signature; drop both together.
    #[allow(dead_code)]
    model_registry: ModelRegistry,
    progress_senders: DashMap<String, broadcast::Sender<JobWsEvent>>,
    /// Latest debug value per node, per job, replayed to WebSocket subscribers
    /// that connect after the node ran.
    debug_values: DashMap<String, BTreeMap<String, JobWsEvent>>,
    /// Presets loaded at startup. Nothing serves them any more: `/api/presets`
    /// and `/api/run` read `presets_dir` live. Kept so `AppState::new` keeps
    /// its signature; drop both together.
    #[allow(dead_code)]
    presets: DashMap<String, Preset>,
    config: RwLock<AppConfig>,
    config_path: PathBuf,
    data_dir: PathBuf,
    workspace_root: PathBuf,
    preview_cache: std::result::Result<Arc<preview_cache::PreviewCache>, String>,
    performance_series: Mutex<VecDeque<RuntimePerformanceSeriesSample>>,
    /// Set by [`AppState::begin_shutdown`]; new jobs and previews are refused.
    shutting_down: std::sync::atomic::AtomicBool,
    /// Jobs whose executors have finished, holding their terminal transition
    /// until `jobs.db` commits it so public state never out-runs durable state.
    unpersisted_terminal: std::sync::Mutex<UnpersistedTerminalState>,
    /// Backoff schedule (in ms) for retrying failed terminal writes, capped at
    /// its final element so retries continue indefinitely until persisted.
    terminal_retry_delays_ms: std::sync::Mutex<Vec<u64>>,
    /// Coordinates queue capacity, in-flight job submissions, and shutdown
    /// without holding a mutex across disk I/O.
    admission: std::sync::Mutex<AdmissionState>,
    admission_notify: tokio::sync::Notify,
    #[cfg(test)]
    after_terminal_persist_hook: std::sync::Mutex<Option<AfterTerminalPersistHook>>,
    #[cfg(test)]
    after_job_claim_hook: std::sync::Mutex<Option<AfterTerminalPersistHook>>,
    /// Held for the life of the state. Declared last so it is released only
    /// after every store above has closed: once `instance.lock` is free, a
    /// new instance can open the data directory.
    #[allow(dead_code)]
    instance_lock: std::result::Result<crate::file_lock::FileLock, String>,
}

#[derive(Default)]
struct UnpersistedTerminalState {
    /// Jobs whose `finish_job` has snapshotted the final outcome and is writing
    /// the initial SQLite update before publishing to `jobs`.
    committing: HashSet<String>,
    /// Jobs whose initial SQLite terminal update failed and are awaiting retry.
    pending: HashMap<String, PendingTerminalTransition>,
    worker_running: bool,
    reset_backoff: bool,
    retry_passes: u64,
}

#[derive(Default)]
struct AdmissionState {
    shutting_down: bool,
    /// Slots reserved by submissions that passed `admit_jobs` and have not yet
    /// published their jobs into `jobs` (or rolled back).
    in_flight: usize,
    /// Job IDs currently being persisted/admitted before runtime publication.
    creating_ids: HashSet<String>,
}

struct AdmissionGuard<'a> {
    state: &'a AppState,
    reserved: usize,
    creating_ids: Vec<String>,
}

impl AdmissionGuard<'_> {
    fn register_creating_ids(&mut self, ids: impl IntoIterator<Item = String>) {
        let collected: Vec<String> = ids.into_iter().collect();
        if collected.is_empty() {
            return;
        }
        let mut guard = self
            .state
            .inner
            .admission
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for id in &collected {
            guard.creating_ids.insert(id.clone());
        }
        self.creating_ids.extend(collected);
    }
}

impl Drop for AdmissionGuard<'_> {
    fn drop(&mut self) {
        if self.reserved == 0 && self.creating_ids.is_empty() {
            return;
        }
        let remaining = {
            let mut guard = self
                .state
                .inner
                .admission
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for id in self.creating_ids.drain(..) {
                guard.creating_ids.remove(&id);
            }
            guard.in_flight = guard.in_flight.saturating_sub(self.reserved);
            self.reserved = 0;
            guard.in_flight
        };
        if remaining == 0 {
            self.state.inner.admission_notify.notify_waiters();
        }
    }
}

struct IdempotencyKeyGuard<'a> {
    state: &'a AppState,
    key: String,
    mutex: Arc<tokio::sync::Mutex<()>>,
    _guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for IdempotencyKeyGuard<'_> {
    fn drop(&mut self) {
        // Drop the owned lock guard first so strong_count reflects only map + local `mutex` + waiters.
        self._guard.take();
        self.state
            .inner
            .idempotency_key_locks
            .remove_if(&self.key, |_, existing| {
                Arc::ptr_eq(existing, &self.mutex) && Arc::strong_count(existing) == 2
            });
    }
}

const INSTANCE_LOCK_FILE: &str = "instance.lock";
/// Under the data directory: where jobs keep the files nodes create for them,
/// such as downloads, so they share the data directory's disk and access
/// rules instead of the system temp directory.
const SCRATCH_DIR: &str = "scratch";

/// Backoff steps between retries of a terminal write that failed; once the end
/// of this slice is reached, retries continue indefinitely at the final step.
const TERMINAL_WRITE_RETRY_DELAYS_MS: [u64; 5] = [250, 1_000, 4_000, 15_000, 30_000];

/// Locks `<data_dir>/instance.lock` for this process; fails when another
/// instance holds it.
fn acquire_instance_lock(data_dir: &StdPath) -> Result<crate::file_lock::FileLock> {
    use anyhow::Context as _;
    std::fs::create_dir_all(data_dir)
        .with_context(|| format!("failed to create data directory {}", data_dir.display()))?;
    let path = data_dir.join(INSTANCE_LOCK_FILE);
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(crate::file_lock::FileLock::new(file)),
        Err(std::fs::TryLockError::WouldBlock) => anyhow::bail!(
            "another Videnoa instance is using the data directory {}; stop it first, or give this instance its own --data-dir or VIDENOA_DATA_DIR",
            data_dir.display()
        ),
        Err(std::fs::TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("failed to lock {}", path.display()))
        }
    }
}

const PRINT_PREVIEW_THROTTLE_MS: u64 = 150;
const WORKFLOW_SOURCE_API_JOBS: &str = "api_jobs";
const WORKFLOW_SOURCE_API_BATCH: &str = "api_batch";
const WORKFLOW_SOURCE_API_RUN_WORKFLOWS: &str = "api_run_workflows";
const WORKFLOW_SOURCE_API_RUN_PRESETS: &str = "api_run_presets";
const DEFAULT_WORKFLOW_NAME_API_JOBS: &str = "ad-hoc workflow";
const DEFAULT_WORKFLOW_NAME_API_BATCH: &str = "batch workflow";
const RERUN_COMPLETED_REJECTION: &str = "cannot rerun completed job";
const PREVIEW_VSYNC_MODE: &str = "vfr";
/// Budget for the preview's metadata probe, separate from the extraction's.
const PREVIEW_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
/// Jobs (and previews) that may hold the GPU at once.
const GPU_SLOTS: usize = 1;
/// Queued plus running jobs the worker accepts; further submissions get 503
/// until some finish, so a runaway client cannot grow the queue without bound.
const MAX_ACTIVE_JOBS: usize = 64;
/// How long a preview waits for the GPU before it reports that it is busy.
/// The wait is FIFO behind queued jobs, so it must not be open-ended.
const PREVIEW_GPU_WAIT: Duration = Duration::from_secs(2);
/// Node types that never touch the GPU or run a frame pipeline. A job made
/// only of these does not take the GPU permit; every other node type,
/// including nested `Workflow` nodes and any type added later, does.
const GPU_FREE_NODE_TYPES: &[&str] = &[
    "WorkflowInput",
    "WorkflowOutput",
    "Constant",
    "Print",
    "PathDivider",
    "PathJoiner",
    "StringTemplate",
    "StringReplace",
    "TypeConversion",
    "HttpRequest",
    "Downloader",
];

impl AppStateInner {
    /// Keep `event` as the latest value of its node, so `job_ws` can replay it
    /// to a subscriber that connects after the node ran (Print usually runs
    /// before the editor's socket is open).
    fn record_debug_value(&self, job_id: &str, event: &NodeDebugValueEvent) {
        if !self.debug_values.contains_key(job_id) {
            // Values are replayed only while the job's progress channel lives;
            // drop those of jobs that finished or were deleted.
            self.debug_values
                .retain(|id, _| self.progress_senders.contains_key(id));
        }
        self.debug_values
            .entry(job_id.to_string())
            .or_default()
            .insert(event.node_id.clone(), JobWsEvent::from(event.clone()));
    }
}

impl AppState {
    /// Fails when the job store could not be opened or restored. The worker
    /// must not start then: with in-memory jobs only, a restart would lose
    /// every job a Controller is polling.
    pub fn ensure_jobs_ready(&self) -> Result<()> {
        self.inner
            .jobs_persistence
            .as_ref()
            .map(|_| ())
            .map_err(|e| anyhow::anyhow!(e.clone()))
    }

    pub fn ensure_auth_ready(&self) -> Result<()> {
        self.inner
            .auth
            .as_ref()
            .map(|_| ())
            .map_err(|e| anyhow::anyhow!(e.clone()))
    }

    pub fn new(
        node_registry: NodeRegistry,
        model_registry: ModelRegistry,
        presets: DashMap<String, Preset>,
        config: AppConfig,
        config_path: PathBuf,
        data_dir: PathBuf,
    ) -> Self {
        // One instance per data directory. Taken before anything in it is
        // opened or written, so a second instance cannot touch the live
        // instance's jobs (startup reconciliation rewrites running rows).
        let instance_lock = acquire_instance_lock(&data_dir).map_err(|e| format!("{e:#}"));
        let not_owned = instance_lock.as_ref().err().cloned();
        if let Some(error) = &not_owned {
            error!(%error, "Data directory is in use");
        } else {
            migrate_legacy_workflows(&config, &data_dir);
            // No job runs yet, so every scratch root left here belongs to a
            // previous run that was killed before it could remove it.
            let scratch = data_dir.join(SCRATCH_DIR);
            match crate::node::remove_abandoned_scratch(&scratch) {
                Ok(0) => {}
                Ok(removed) => info!(
                    removed,
                    path = %scratch.display(),
                    "Removed downloads a previous run left behind"
                ),
                Err(error) => warn!(
                    %error,
                    path = %scratch.display(),
                    "Failed to clean up downloads a previous run left behind"
                ),
            }
        }
        let auth = match &not_owned {
            Some(error) => Err(error.clone()),
            None => {
                auth::AuthService::open(&data_dir, config.auth.clone()).map_err(|e| e.to_string())
            }
        };
        let jobs = DashMap::new();
        let workspace_root = data_dir.join("workspace");
        if let Err(err) = std::fs::create_dir_all(&workspace_root) {
            warn!(
                error = %err,
                workspace_root = %workspace_root.display(),
                "Failed to initialize remote file workspace"
            );
        }

        let jobs_persistence = match &not_owned {
            Some(error) => Err(anyhow::anyhow!(error.clone())),
            None => JobsPersistence::new(&data_dir),
        };
        let jobs_persistence = jobs_persistence.and_then(|persistence| {
            let (restored_jobs, interrupted) =
                persistence.load_jobs_for_startup_with_interrupted()?;
            info!(
                restored_count = restored_jobs.len(),
                db_path = %persistence.db_path().display(),
                "Restored persisted jobs into runtime state"
            );
            let recorded_staged = persistence.list_staged_file_records()?;
            if !interrupted.is_empty() || !recorded_staged.is_empty() {
                let sweep = staged_outputs::sweep_interrupted_jobs_with_recorded(
                    restored_jobs
                        .iter()
                        .filter(|job| interrupted.contains(&job.id)),
                    &recorded_staged,
                );
                for (job_id, path) in sweep.completed_records {
                    if let Err(err) = persistence.remove_staged_file_record(&job_id, &path) {
                        warn!(
                            %job_id,
                            path = %path.display(),
                            error = ?err,
                            "Failed to clear staged output record after startup sweep"
                        );
                    }
                }
                info!(
                    interrupted = interrupted.len(),
                    recorded = recorded_staged.len(),
                    removed = sweep.removed,
                    "Cleaned up after jobs the previous run left running"
                );
            }
            for job in restored_jobs {
                jobs.insert(job.id.clone(), job);
            }
            Ok(persistence)
        });
        let jobs_persistence = jobs_persistence.map_err(|err| {
            error!(error = %format!("{err:#}"), data_dir = %data_dir.display(), "Job store unavailable");
            format!(
                "job store unavailable in {}: {err:#}",
                data_dir.display()
            )
        });

        let preview_cache = match &not_owned {
            Some(error) => Err(error.clone()),
            None => preview_cache::PreviewCache::open(&data_dir).map_err(|e| format!("{e:#}")),
        };
        Self {
            inner: Arc::new(AppStateInner {
                auth,
                iroh: iroh::Runtime::default(),
                settings_lock: tokio::sync::Mutex::new(()),
                job_delete_lock: tokio::sync::Mutex::new(()),
                idempotency_key_locks: DashMap::new(),
                jobs,
                batch_outputs: DashMap::new(),
                jobs_persistence,
                gpu_semaphore: Arc::new(Semaphore::new(GPU_SLOTS)),
                node_registry,
                model_registry,
                progress_senders: DashMap::new(),
                debug_values: DashMap::new(),
                presets,
                config: RwLock::new(config),
                config_path,
                data_dir,
                workspace_root,
                preview_cache,
                performance_series: Mutex::new(VecDeque::new()),
                shutting_down: std::sync::atomic::AtomicBool::new(false),
                unpersisted_terminal: std::sync::Mutex::new(UnpersistedTerminalState::default()),
                terminal_retry_delays_ms: std::sync::Mutex::new(
                    TERMINAL_WRITE_RETRY_DELAYS_MS.to_vec(),
                ),
                admission: std::sync::Mutex::new(AdmissionState::default()),
                admission_notify: tokio::sync::Notify::new(),
                #[cfg(test)]
                after_terminal_persist_hook: std::sync::Mutex::new(None),
                #[cfg(test)]
                after_job_claim_hook: std::sync::Mutex::new(None),
                instance_lock,
            }),
        }
    }

    #[cfg(test)]
    fn persist_job_snapshot(&self, job: &Job) -> Result<()> {
        self.job_store()?.upsert_job(job)
    }

    fn persist_job_transition(&self, job: &Job) -> Result<()> {
        self.job_store()?.update_job(job)
    }

    fn job_store(&self) -> Result<&JobsPersistence> {
        self.inner
            .jobs_persistence
            .as_ref()
            .map_err(|e| anyhow::anyhow!(e.clone()))
    }

    /// Running, queued and cancelling (active, cancel requested) job counts.
    fn active_job_counts(&self) -> (usize, usize, usize) {
        let (mut running, mut queued, mut cancelling) = (0, 0, 0);
        for job in self.inner.jobs.iter() {
            match job.status {
                JobStatus::Running => running += 1,
                JobStatus::Queued => queued += 1,
                _ => continue,
            }
            if job.cancel_request.is_some() {
                cancelling += 1;
            }
        }
        (running, queued, cancelling)
    }

    /// Starts an orderly stop. New jobs and previews are refused with 503,
    /// and every queued or running job is asked to stop with reason
    /// `shutdown`. The request is persisted, so a job whose executor does not
    /// exit in time is restored with that reason on the next start.
    pub fn begin_shutdown(&self) {
        use std::sync::atomic::Ordering;
        {
            let mut admission = self
                .inner
                .admission
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if admission.shutting_down {
                return;
            }
            admission.shutting_down = true;
            self.inner.shutting_down.store(true, Ordering::SeqCst);
        }
        self.inner.admission_notify.notify_waiters();
        // Cancel every job first, then write. Writing while iterating held
        // the job map's locks across disk I/O, so on a slow disk a queued job
        // not yet reached could start, or even complete, mid-shutdown.
        let requests: Vec<(String, CancelRequest)> = self
            .inner
            .jobs
            .iter_mut()
            .filter_map(|mut job| {
                if job.status.is_terminal() || self.is_terminal_committing_or_pending(&job.id) {
                    return None;
                }
                job.request_cancel(CancelReason::Shutdown);
                Some((job.id.clone(), job.cancel_request?))
            })
            .collect();
        if requests.is_empty() {
            return;
        }
        let Ok(store) = self.job_store() else {
            return;
        };
        for (job_id, request) in requests {
            // Only the cancel columns: the executor may already have written
            // a newer status.
            if let Err(err) = store.record_cancel_request(&job_id, &request) {
                error!(%job_id, error = ?err, "Failed to persist shutdown cancel request");
            }
        }
    }

    /// Waits up to `grace` for every job's executor to exit and returns the
    /// ids of the jobs still running then. Those stay `running` in the job
    /// store, with their cancel request; the next start marks them cancelled
    /// and removes the staged outputs they left behind.
    pub async fn wait_for_jobs_to_stop(&self, grace: Duration) -> Vec<String> {
        let deadline = Instant::now() + grace;
        loop {
            let notified = self.inner.admission_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let in_flight = self.in_flight_admissions();
            let pending_terminal_ids = self.pending_terminal_ids();
            let active: Vec<String> = self
                .inner
                .jobs
                .iter()
                .filter(|job| !job.status.is_terminal() && !pending_terminal_ids.contains(&job.id))
                .map(|job| job.id.clone())
                .collect();
            if (in_flight == 0 && active.is_empty()) || Instant::now() >= deadline {
                self.write_unpersisted_terminal_states();
                return active;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            let sleep_for = remaining.min(Duration::from_millis(50));
            tokio::select! {
                _ = &mut notified => {}
                _ = tokio::time::sleep(sleep_for) => {}
            }
        }
    }

    fn in_flight_admissions(&self) -> usize {
        self.inner
            .admission
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .in_flight
    }

    fn pending_terminal_ids(&self) -> HashSet<String> {
        self.inner
            .unpersisted_terminal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pending
            .keys()
            .cloned()
            .collect()
    }

    #[cfg(test)]
    fn has_pending_terminal(&self, job_id: &str) -> bool {
        self.inner
            .unpersisted_terminal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pending
            .contains_key(job_id)
    }

    fn is_terminal_committing_or_pending(&self, job_id: &str) -> bool {
        let guard = self
            .inner
            .unpersisted_terminal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.committing.contains(job_id) || guard.pending.contains_key(job_id)
    }

    fn mark_terminal_committing(&self, job_id: &str) {
        self.inner
            .unpersisted_terminal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .committing
            .insert(job_id.to_owned());
    }

    fn clear_terminal_tracking(&self, job_id: &str) {
        let mut guard = self
            .inner
            .unpersisted_terminal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.committing.remove(job_id);
        guard.pending.remove(job_id);
    }

    #[cfg(test)]
    fn run_after_terminal_persist_hook(&self, job_id: &str) {
        let hook = self
            .inner
            .after_terminal_persist_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(hook) = hook {
            hook(job_id);
        }
    }

    #[cfg(test)]
    fn run_after_job_claim_hook(&self, job_id: &str) {
        let hook = self
            .inner
            .after_job_claim_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(hook) = hook {
            hook(job_id);
        }
    }

    async fn lock_idempotency_key(&self, key: &str) -> IdempotencyKeyGuard<'_> {
        let mutex = self
            .inner
            .idempotency_key_locks
            .entry(key.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .value()
            .clone();
        // Built before waiting, so a caller cancelled while waiting still runs
        // the pruning Drop. The pending lock future, declared later, is
        // dropped first and releases its own reference.
        let mut entry = IdempotencyKeyGuard {
            state: self,
            key: key.to_owned(),
            mutex,
            _guard: None,
        };
        entry._guard = Some(Arc::clone(&entry.mutex).lock_owned().await);
        entry
    }

    fn is_creating_job(&self, job_id: &str) -> bool {
        self.inner
            .admission
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .creating_ids
            .contains(job_id)
    }

    /// True once `job_id` has exited pre-acceptance admission and is live in
    /// `self.inner.jobs` (so `GET /api/jobs/{id}` and idempotent receipts agree).
    fn is_accepted_idempotent_job(&self, job_id: &str) -> bool {
        let creating = self.is_creating_job(job_id);
        !creating && self.inner.jobs.contains_key(job_id)
    }

    /// Publishes an already-persisted terminal transition into in-memory state
    /// and closes the job's live progress channel.
    fn publish_terminal_transition(&self, transition: &PendingTerminalTransition) {
        if let Some(mut job) = self.inner.jobs.get_mut(&transition.job_id) {
            apply_pending_terminal(&mut job, transition);
            self.clear_terminal_tracking(&transition.job_id);
        } else {
            self.clear_terminal_tracking(&transition.job_id);
        }
        self.inner.progress_senders.remove(&transition.job_id);
    }

    /// Writes the terminal states that failed to persist; returns how many
    /// are still unwritten.
    fn write_unpersisted_terminal_states(&self) -> usize {
        let pending: Vec<(String, PendingTerminalTransition)> = {
            let mut guard = self
                .inner
                .unpersisted_terminal
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.retry_passes = guard.retry_passes.saturating_add(1);
            guard
                .pending
                .iter()
                .map(|(id, transition)| (id.clone(), transition.clone()))
                .collect()
        };
        for (job_id, transition) in pending {
            let snapshot = self.inner.jobs.get(&job_id).map(|job| {
                let mut terminal_job = job.clone();
                apply_pending_terminal(&mut terminal_job, &transition);
                terminal_job
            });
            match snapshot {
                // A job deleted since then has no row left to fix.
                None => {
                    if let Ok(store) = self.job_store() {
                        store.remove_pending_terminal_sidecar(&job_id);
                    }
                    self.clear_terminal_tracking(&job_id);
                }
                Some(job) => match self.persist_job_transition(&job) {
                    Ok(()) => {
                        if let Ok(store) = self.job_store() {
                            store.remove_pending_terminal_sidecar(&job_id);
                        }
                        self.publish_terminal_transition(&transition);
                        info!(%job_id, status = ?transition.status, "Persisted terminal transition on retry");
                    }
                    Err(err) => {
                        if let Ok(store) = self.job_store() {
                            if !store.pending_terminal_sidecar_path(&job_id).exists() {
                                if let Err(sidecar_err) =
                                    store.write_pending_terminal_sidecar(&transition)
                                {
                                    warn!(
                                        %job_id,
                                        error = ?sidecar_err,
                                        "Failed to write pending terminal sidecar during retry"
                                    );
                                }
                            }
                        }
                        warn!(%job_id, error = ?err, "Terminal transition still not persisted");
                    }
                },
            }
        }
        self.inner.unpersisted_terminal.lock().map_or_else(
            |poisoned| poisoned.into_inner().pending.len(),
            |state| state.pending.len(),
        )
    }

    /// Records that `transition` did not reach `jobs.db` and spawns (or resets)
    /// a background retry task with capped backoff that keeps retrying until
    /// persisted, shut down, or `AppState` is dropped.
    fn retry_terminal_write(&self, transition: PendingTerminalTransition) {
        let should_spawn = {
            let mut guard = self
                .inner
                .unpersisted_terminal
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.committing.remove(&transition.job_id);
            guard.pending.insert(transition.job_id.clone(), transition);
            if guard.worker_running {
                guard.reset_backoff = true;
                false
            } else {
                guard.worker_running = true;
                guard.reset_backoff = false;
                true
            }
        };
        if !should_spawn {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            let mut guard = self
                .inner
                .unpersisted_terminal
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.worker_running = false;
            return;
        };
        let weak: Weak<AppStateInner> = Arc::downgrade(&self.inner);
        runtime.spawn(async move {
            let mut step: usize = 0;
            loop {
                let delay = {
                    let Some(inner) = weak.upgrade() else {
                        return;
                    };
                    let reset = {
                        let mut guard = inner
                            .unpersisted_terminal
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        std::mem::replace(&mut guard.reset_backoff, false)
                    };
                    if reset {
                        step = 0;
                    }
                    let delays = inner
                        .terminal_retry_delays_ms
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let ms = delays
                        .get(step)
                        .copied()
                        .or_else(|| delays.last().copied())
                        .unwrap_or(1_000);
                    Duration::from_millis(ms)
                };
                step = step.saturating_add(1);
                tokio::time::sleep(delay).await;

                let Some(inner) = weak.upgrade() else {
                    return;
                };
                if inner
                    .shutting_down
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    let mut guard = inner
                        .unpersisted_terminal
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard.worker_running = false;
                    return;
                }
                let state = AppState { inner };
                state.write_unpersisted_terminal_states();
                let stop = {
                    let mut guard = state
                        .inner
                        .unpersisted_terminal
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if guard.pending.is_empty() {
                        guard.worker_running = false;
                        true
                    } else {
                        false
                    }
                };
                drop(state);
                if stop {
                    return;
                }
            }
        });
    }

    fn ensure_not_shutting_down(&self) -> Result<(), AppError> {
        if self
            .inner
            .shutting_down
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(
                AppError::ServiceUnavailable("worker is shutting down".to_owned())
                    .with_code(ErrorCode::ShuttingDown),
            );
        }
        Ok(())
    }

    /// Reserves `additional` queue slots without holding a mutex across disk I/O.
    /// Dropping the returned [`AdmissionGuard`] releases any uncommitted slots.
    fn admit_jobs(&self, additional: usize) -> Result<AdmissionGuard<'_>, AppError> {
        let mut guard = self
            .inner
            .admission
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.shutting_down
            || self
                .inner
                .shutting_down
                .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(
                AppError::ServiceUnavailable("worker is shutting down".to_owned())
                    .with_code(ErrorCode::ShuttingDown),
            );
        }
        let (running, queued, _) = self.active_job_counts();
        let queued_or_admitted = queued.saturating_add(guard.in_flight);
        if running
            .saturating_add(queued_or_admitted)
            .saturating_add(additional)
            > MAX_ACTIVE_JOBS
        {
            return Err(AppError::ServiceUnavailable(format!(
                "job queue is full ({running} running, {queued_or_admitted} queued, limit {MAX_ACTIVE_JOBS}); retry after some jobs finish"
            ))
            .with_code(ErrorCode::QueueFull));
        }
        guard.in_flight = guard.in_flight.saturating_add(additional);
        drop(guard);
        Ok(AdmissionGuard {
            state: self,
            reserved: additional,
            creating_ids: Vec::new(),
        })
    }

    fn rollback_unpublished_jobs(&self, unpublished_jobs: &[Job]) {
        if let Ok(persistence) = &self.inner.jobs_persistence {
            for job in unpublished_jobs {
                if let Err(rollback_error) = persistence.delete_job(&job.id) {
                    error!(
                        job_id = %job.id,
                        error = ?rollback_error,
                        "Failed to roll back in-flight job after abort/shutdown"
                    );
                    let shutdown_cancel = CancelRequest {
                        requested_at: Utc::now(),
                        reason: CancelReason::Shutdown,
                    };
                    let _ = persistence.record_cancel_request(&job.id, &shutdown_cancel);
                }
            }
        }
    }

    /// Promotes `admitting` database rows to `queued`, publishes `jobs` into
    /// runtime state, and spawns their executors — or rolls back their
    /// unpublished database rows and returns 503 when shutdown started while
    /// database persistence was in flight.
    fn commit_admitted_jobs(
        &self,
        mut admission: AdmissionGuard<'_>,
        jobs: Vec<Job>,
    ) -> Result<(), AppError> {
        let already_shutting_down = {
            let guard = self
                .inner
                .admission
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.shutting_down
                || self
                    .inner
                    .shutting_down
                    .load(std::sync::atomic::Ordering::SeqCst)
        };
        if already_shutting_down {
            self.rollback_unpublished_jobs(&jobs);
            drop(admission);
            return Err(
                AppError::ServiceUnavailable("worker is shutting down".to_owned())
                    .with_code(ErrorCode::ShuttingDown),
            );
        }

        let job_ids: Vec<String> = jobs.iter().map(|job| job.id.clone()).collect();
        if let Err(error) = self
            .job_store()
            .and_then(|store| store.activate_admitted_jobs(&job_ids))
        {
            self.rollback_unpublished_jobs(&jobs);
            drop(admission);
            return Err(AppError::Internal(format!(
                "failed to activate admitted job: {error:#}"
            )));
        }

        let outcome = {
            let mut guard = self
                .inner
                .admission
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.shutting_down
                || self
                    .inner
                    .shutting_down
                    .load(std::sync::atomic::Ordering::SeqCst)
            {
                Err(jobs)
            } else {
                let mut spawn_list = Vec::with_capacity(jobs.len());
                for job in jobs {
                    let id = job.id.clone();
                    let workflow_source = job.workflow_source.clone();
                    let (sender, _receiver) = broadcast::channel::<JobWsEvent>(64);
                    self.inner.progress_senders.insert(id.clone(), sender);
                    self.inner.jobs.insert(id.clone(), job);
                    guard.creating_ids.remove(&id);
                    spawn_list.push((id, workflow_source));
                }
                for id in admission.creating_ids.drain(..) {
                    guard.creating_ids.remove(&id);
                }
                guard.in_flight = guard.in_flight.saturating_sub(admission.reserved);
                admission.reserved = 0;
                let drained = guard.in_flight == 0;
                drop(guard);
                if drained {
                    self.inner.admission_notify.notify_waiters();
                }
                Ok(spawn_list)
            }
        };

        let spawn_list = match outcome {
            Ok(spawn_list) => spawn_list,
            Err(unpublished_jobs) => {
                // Keep `admission` alive across rollback so `wait_for_jobs_to_stop`
                // waits until unpublished rows are cleaned up before returning.
                self.rollback_unpublished_jobs(&unpublished_jobs);
                drop(admission);
                return Err(
                    AppError::ServiceUnavailable("worker is shutting down".to_owned())
                        .with_code(ErrorCode::ShuttingDown),
                );
            }
        };

        for (id, workflow_source) in spawn_list {
            let state_clone = self.clone();
            let job_id = id.clone();
            tokio::spawn(async move {
                run_job(state_clone, job_id).await;
            });
            info!(job_id = %id, workflow_source, "Job created");
        }
        Ok(())
    }

    fn preview_cache(&self) -> Result<&Arc<preview_cache::PreviewCache>, AppError> {
        self.inner
            .preview_cache
            .as_ref()
            .map_err(|e| AppError::Internal(e.clone()))
    }

    /// Resolve workflows_dir relative to the data directory.
    pub async fn resolve_workflows_dir(&self) -> PathBuf {
        let config = self.inner.config.read().await;
        config.paths.resolved_workflows_dir(&self.inner.data_dir)
    }
}

/// Copies workflows an older build saved under `<cwd>/data/workflows` into
/// the data directory's workflows folder; see
/// [`crate::config::migrate_legacy_workflows_dir`].
fn migrate_legacy_workflows(config: &AppConfig, data_dir: &StdPath) {
    let Ok(cwd) = std::env::current_dir() else {
        return;
    };
    match crate::config::migrate_legacy_workflows_dir(&config.paths, data_dir, &cwd) {
        Ok(0) => {}
        Ok(copied) => info!(
            copied,
            from = %cwd.join("data/workflows").display(),
            to = %config.paths.resolved_workflows_dir(data_dir).display(),
            "Copied saved workflows into the data directory; the originals were left in place"
        ),
        Err(error) => warn!(
            error = %format!("{error:#}"),
            "Failed to copy saved workflows from the old location into the data directory"
        ),
    }
}

/// The workflow with each relative `model_path` param resolved against
/// `paths.models_dir` (see [`crate::config::PathsConfig::resolve_model_path`]).
/// Only the executed copy changes; a job keeps the workflow as submitted.
fn resolve_workflow_model_paths(
    workflow: &PipelineGraph,
    paths: &crate::config::PathsConfig,
) -> Result<PipelineGraph> {
    let mut document = serde_json::to_value(workflow)?;
    paths.resolve_model_paths_in(&mut document);
    Ok(serde_json::from_value(document)?)
}

pub fn load_builtin_presets(dir: &StdPath) -> DashMap<String, Preset> {
    let presets = DashMap::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) => {
            warn!("Failed to read presets directory {}: {e}", dir.display());
            return presets;
        }
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }

        let slug = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();

        match std::fs::read_to_string(&path) {
            Ok(contents) => match serde_json::from_str::<Preset>(&contents) {
                Ok(preset) => {
                    info!(id = %slug, name = %preset.name, "Loaded preset");
                    presets.insert(slug, preset);
                }
                Err(e) => warn!("Failed to parse preset {}: {e}", path.display()),
            },
            Err(e) => warn!("Failed to read preset {}: {e}", path.display()),
        }
    }

    presets
}

#[derive(Clone)]
pub struct Job {
    pub id: String,
    pub status: JobStatus,
    pub workflow: PipelineGraph,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub progress: Option<ProgressUpdate>,
    pub error: Option<String>,
    pub cancel_token: CancellationToken,
    pub params: Option<HashMap<String, serde_json::Value>>,
    pub workflow_name: String,
    pub workflow_source: String,
    pub rerun_of_job_id: Option<String>,
    /// Set once something asked a queued or running job to stop. The job keeps
    /// its status (and the GPU permit) until its executor has exited.
    pub cancel_request: Option<CancelRequest>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl JobStatus {
    fn is_terminal(self) -> bool {
        matches!(
            self,
            JobStatus::Completed | JobStatus::Failed | JobStatus::Cancelled
        )
    }
}

/// Why a queued or running job was asked to stop. `cancelled` alone cannot
/// tell a user's cancel from a restart, so responses carry this code too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelReason {
    /// A client cancelled it (`DELETE /api/jobs/{id}` on an active job).
    User,
    /// The worker shut down while the job was active.
    Shutdown,
    /// The worker restarted (or crashed) while the job was active.
    Restart,
}

impl CancelReason {
    /// The `error` text of a job cancelled for this reason.
    fn message(self) -> &'static str {
        match self {
            CancelReason::User => "job cancelled at user request",
            CancelReason::Shutdown => "job interrupted by worker shutdown",
            CancelReason::Restart => "job interrupted by worker restart",
        }
    }
}

impl From<JobStatus> for videnoa_protocol::JobStatus {
    fn from(status: JobStatus) -> Self {
        match status {
            JobStatus::Queued => Self::Queued,
            JobStatus::Running => Self::Running,
            JobStatus::Completed => Self::Completed,
            JobStatus::Failed => Self::Failed,
            JobStatus::Cancelled => Self::Cancelled,
        }
    }
}

impl From<CancelReason> for videnoa_protocol::CancelReason {
    fn from(reason: CancelReason) -> Self {
        match reason {
            CancelReason::User => Self::User,
            CancelReason::Shutdown => Self::Shutdown,
            CancelReason::Restart => Self::Restart,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CancelRequest {
    pub requested_at: DateTime<Utc>,
    pub reason: CancelReason,
}

impl Job {
    /// Asks an active job to stop. The first request's reason wins.
    fn request_cancel(&mut self, reason: CancelReason) {
        if self.status.is_terminal() {
            return;
        }
        self.cancel_request.get_or_insert(CancelRequest {
            requested_at: Utc::now(),
            reason,
        });
        self.cancel_token.cancel();
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum JobWsEvent {
    Progress {
        current_frame: u64,
        total_frames: Option<u64>,
        fps: f32,
        eta_seconds: Option<f64>,
    },
    NodeDebugValue {
        node_id: String,
        node_type: String,
        value_preview: String,
        truncated: bool,
        preview_max_chars: usize,
    },
}

impl From<ProgressUpdate> for JobWsEvent {
    fn from(value: ProgressUpdate) -> Self {
        Self::Progress {
            current_frame: value.current_frame,
            total_frames: value.total_frames,
            fps: value.fps,
            eta_seconds: value.eta_seconds,
        }
    }
}

impl From<NodeDebugValueEvent> for JobWsEvent {
    fn from(value: NodeDebugValueEvent) -> Self {
        Self::NodeDebugValue {
            node_id: value.node_id,
            node_type: value.node_type,
            value_preview: value.value_preview,
            truncated: value.truncated,
            preview_max_chars: value.preview_max_chars,
        }
    }
}

#[derive(Debug)]
struct NodeDebugEventThrottle {
    window: Duration,
    last_emit_by_node_id: HashMap<String, Instant>,
}

#[derive(Clone, Copy)]
struct ProgressFpsBaseline {
    first_frame: u64,
    first_frame_instant: Instant,
}

fn estimate_input_fps_from_second_frame(
    baseline: Option<ProgressFpsBaseline>,
    current_frame: u64,
    now: Instant,
) -> (Option<ProgressFpsBaseline>, f32) {
    if current_frame == 0 {
        return (baseline, 0.0);
    }

    match baseline {
        None => (
            Some(ProgressFpsBaseline {
                first_frame: current_frame,
                first_frame_instant: now,
            }),
            0.0,
        ),
        Some(existing) => {
            if current_frame < existing.first_frame {
                return (
                    Some(ProgressFpsBaseline {
                        first_frame: current_frame,
                        first_frame_instant: now,
                    }),
                    0.0,
                );
            }

            if current_frame == existing.first_frame {
                return (Some(existing), 0.0);
            }

            let elapsed = now
                .saturating_duration_since(existing.first_frame_instant)
                .as_secs_f64();
            if elapsed <= 0.0 {
                return (Some(existing), 0.0);
            }

            let frames_since_first = (current_frame - existing.first_frame) as f64;
            (Some(existing), (frames_since_first / elapsed) as f32)
        }
    }
}

impl NodeDebugEventThrottle {
    fn new(window: Duration) -> Self {
        Self {
            window,
            last_emit_by_node_id: HashMap::new(),
        }
    }

    fn should_emit(&mut self, node_id: &str, now: Instant) -> bool {
        if let Some(last_emit_at) = self.last_emit_by_node_id.get(node_id) {
            if now
                .checked_duration_since(*last_emit_at)
                .is_some_and(|elapsed| elapsed < self.window)
            {
                return false;
            }
        }

        self.last_emit_by_node_id.insert(node_id.to_string(), now);
        true
    }
}

#[derive(Deserialize)]
pub struct CreateJobRequest {
    pub workflow: serde_json::Value,
    #[serde(default)]
    pub workflow_name: Option<String>,
    #[serde(default)]
    pub params: Option<HashMap<String, serde_json::Value>>,
}

/// `POST /api/run`'s body. Fields a newer Controller adds are ignored, except
/// `file_paths`: it belongs to `POST /api/batch`, and running the named
/// workflow without those inputs would be wrong.
#[derive(Deserialize)]
struct RunWorkflowBody {
    #[serde(flatten)]
    request: RunWorkflowRequest,
    #[serde(default)]
    file_paths: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
pub struct BatchRequest {
    pub file_paths: Vec<String>,
    pub workflow: serde_json::Value,
}

#[derive(Serialize)]
pub struct BatchResponse {
    pub job_ids: Vec<String>,
    pub total: usize,
}

/// Build identity of the running server.
///
/// The frontend is embedded in this binary, so a bundle-side constant would
/// only restate what the build already knows -- and it would be wrong in
/// development, where a proxied dev bundle may be talking to any build.
#[derive(Serialize)]
pub struct AboutResponse {
    pub name: String,
    pub version: String,
    pub source_url: String,
}

#[derive(Deserialize)]
pub struct FsListQuery {
    pub base: Option<String>,
    pub prefix: Option<String>,
}

#[derive(Deserialize)]
pub struct FsBrowseQuery {
    pub path: Option<String>,
    pub prefix: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct FsEntry {
    pub name: String,
    pub is_dir: bool,
    pub path: String,
}

#[derive(Deserialize)]
pub struct ExtractFramesRequest {
    pub video_path: String,
    pub count: u32,
}

#[derive(Serialize)]
pub struct FrameInfo {
    pub index: u32,
    pub url: String,
}

#[derive(Serialize)]
pub struct ExtractFramesResponse {
    pub preview_id: String,
    pub frames: Vec<FrameInfo>,
}

#[derive(Deserialize)]
pub struct ProcessFrameRequest {
    pub preview_id: String,
    pub frame_index: u32,
    pub workflow: serde_json::Value,
}

#[derive(Serialize)]
pub struct ProcessFrameResponse {
    pub processed_url: String,
}

#[derive(Deserialize)]
pub struct SaveWorkflowRequest {
    pub name: String,
    pub description: String,
    pub workflow: serde_json::Value,
    /// File to write, as `GET /api/workflows` lists it. When absent the file
    /// name is derived from `name`.
    #[serde(default)]
    pub filename: Option<String>,
    /// Replace an existing file. Without it the save is create-only and an
    /// existing file answers 409 `workflow_exists`.
    #[serde(default)]
    pub overwrite: bool,
}

// ─── Embedded frontend assets (release builds only) ──────────────────────────

// Debug builds serve `web/dist` from disk, so nothing references rust-embed
// there; this keeps Cargo's `unused_dependencies` lint from flagging it.
#[cfg(debug_assertions)]
use rust_embed as _;

#[cfg(not(debug_assertions))]
#[derive(rust_embed::RustEmbed)]
#[folder = "../../web/dist"]
struct FrontendAssets;

#[cfg(not(debug_assertions))]
async fn embedded_static_handler(uri: axum::http::Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };

    match FrontendAssets::get(path) {
        Some(file) => {
            let mime = mime_guess::from_path(path).first_or_octet_stream();
            (
                [(axum::http::header::CONTENT_TYPE, mime.as_ref())],
                file.data,
            )
                .into_response()
        }
        None => match FrontendAssets::get("index.html") {
            Some(index) => (
                [(axum::http::header::CONTENT_TYPE, "text/html")],
                index.data,
            )
                .into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        },
    }
}

// ─── Router ──────────────────────────────────────────────────────────────────

pub fn app_router(state: AppState) -> Router {
    app_router_with_static(state, None)
}

pub fn api_router(state: AppState) -> Router {
    Router::new()
        .route("/api/iroh", get(iroh::status))
        .route("/api/about", get(about))
        .route("/api/config", get(get_config).put(update_config))
        .route("/api/performance/current", get(get_performance_current))
        .route("/api/performance/overview", get(get_performance_overview))
        .route("/api/performance/export", get(get_performance_export))
        .route(
            "/api/performance/capabilities",
            get(get_performance_capabilities),
        )
        .route("/api/jobs", post(create_job).get(list_jobs))
        .route("/api/run", post(run_workflow_by_name))
        .route("/api/run/validate", post(validate_run_workflow))
        .route("/api/jobs/{id}", get(get_job).delete(delete_job_history))
        .route("/api/jobs/{id}/rerun", post(rerun_job))
        .route("/api/jobs/{id}/cancel", post(cancel_job))
        .route(
            "/api/jobs/by-idempotency-key/{key}",
            get(get_job_by_idempotency_key).delete(cancel_idempotency_key),
        )
        .route("/api/nodes", get(list_nodes))
        .route("/api/models", get(list_models))
        .route("/api/models/{filename}/inspect", get(inspect_model))
        .route("/api/batch", post(create_batch))
        .route("/api/presets", get(list_presets))
        .route("/api/workflows", get(list_workflows).post(save_workflow))
        .route(
            "/api/workflows/{filename}/interface",
            get(get_workflow_interface),
        )
        .route("/api/workflows/{filename}", delete(delete_workflow))
        .route("/api/jellyfin/libraries", get(jellyfin_libraries))
        .route("/api/jellyfin/items", get(jellyfin_items))
        .route("/api/files", delete(files::reject_workspace_root_delete))
        .route("/api/files/", delete(files::reject_workspace_root_delete))
        .route(
            "/api/files/{*path}",
            get(files::get_file_or_stat)
                .put(files::upload_file)
                .delete(files::delete_file),
        )
        .route("/api/fs/list", get(list_fs))
        .route("/api/fs/browse", get(browse_fs))
        .route("/api/preview/extract", post(extract_frames))
        .route("/api/preview/process", post(process_frame))
        .route("/api/preview/{preview_id}", delete(delete_preview))
        .route(
            "/api/preview/frames/{preview_id}/{filename}",
            get(serve_preview_frame),
        )
        .route("/api/{*path}", any(api_route_not_found))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth::protect,
        ))
        .route("/api/health", get(health))
        .route("/api/jobs/{id}/ws", any(job_ws))
        .route("/api/auth/session", get(auth::session))
        .route("/api/auth/login", post(auth::login))
        .route("/api/auth/logout", post(auth::logout))
        .route(
            "/api/auth/password",
            axum::routing::put(auth::set_password).delete(auth::disable),
        )
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth::check_host,
        ))
        .with_state(state)
}

pub fn app_router_with_static(state: AppState, static_dir: Option<&StdPath>) -> Router {
    let api = api_router(state);
    #[cfg(not(debug_assertions))]
    {
        let _ = static_dir;
        api.fallback(embedded_static_handler)
    }
    #[cfg(debug_assertions)]
    {
        if let Some(dir) = static_dir {
            let index = dir.join("index.html");
            let spa = ServeDir::new(dir).fallback(ServeFile::new(index));
            api.fallback_service(spa)
        } else {
            api
        }
    }
}

async fn health(State(state): State<AppState>) -> Json<HealthResponse> {
    let (running, queued, cancelling) = state.active_job_counts();
    Json(HealthResponse {
        status: HealthStatus::Ok,
        gpu_slots: Some(GPU_SLOTS),
        running: Some(running),
        queued: Some(queued),
        cancelling: Some(cancelling),
        protocol: Some(PROTOCOL_VERSION),
    })
}

/// Reports the build identity of this server.
///
/// Authenticated on purpose. `/api/health` answers without a session so a probe
/// can confirm the port is alive; a precise build fingerprint is a different
/// thing and belongs behind the same gate as the rest of the application.
async fn about() -> Json<AboutResponse> {
    Json(AboutResponse {
        name: "Videnoa".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        source_url: "https://github.com/ControlNet/videnoa".to_string(),
    })
}

#[derive(Clone)]
struct RuntimePerformanceSample {
    metrics: serde_json::Map<String, serde_json::Value>,
    has_cpu_metrics: bool,
    has_memory_metrics: bool,
    has_gpu_metrics: bool,
    has_vram_metrics: bool,
}

#[derive(Clone)]
struct RuntimePerformanceSeriesSample {
    timestamp_ms: i64,
    metrics: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone, Copy)]
struct CpuTimes {
    total_ticks: u64,
    idle_ticks: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct NvidiaSmiGpuSnapshot {
    gpu_util_percent: f64,
    vram_used_bytes: u64,
    vram_total_bytes: u64,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq)]
struct NvidiaSmiGpuRow {
    index: u32,
    uuid: String,
    snapshot: NvidiaSmiGpuSnapshot,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct NvidiaSmiComputeAppRow {
    pid: u32,
    gpu_uuid: String,
    vram_bytes: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct SelectedNvidiaSmiMetrics {
    snapshot: NvidiaSmiGpuSnapshot,
    process_vram_used_bytes: Option<u64>,
}

const BYTES_PER_MIB: u64 = 1024 * 1024;
const PERFORMANCE_EXPORT_RETENTION_SAMPLES: usize = 180;
static PREVIOUS_CPU_TIMES: OnceLock<Mutex<Option<CpuTimes>>> = OnceLock::new();

fn read_proc_meminfo_kib(key: &str) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let contents = std::fs::read_to_string("/proc/meminfo").ok()?;
        for line in contents.lines() {
            if let Some(rest) = line.strip_prefix(key) {
                let raw_value = rest.trim().strip_suffix("kB")?.trim();
                return raw_value.parse::<u64>().ok();
            }
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = key;
        None
    }
}

fn read_process_rss_kib() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let contents = std::fs::read_to_string("/proc/self/status").ok()?;
        for line in contents.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                let raw_value = rest.trim().strip_suffix("kB")?.trim();
                return raw_value.parse::<u64>().ok();
            }
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn parse_proc_stat_cpu_line(line: &str) -> Option<CpuTimes> {
    let mut fields = line.split_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }

    let ticks: Vec<u64> = fields
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .map(str::parse::<u64>)
        .collect::<std::result::Result<Vec<_>, _>>()
        .ok()?;

    if ticks.len() < 4 {
        return None;
    }

    let idle_ticks = ticks[3].saturating_add(*ticks.get(4).unwrap_or(&0));
    let total_ticks = ticks.into_iter().sum();
    if total_ticks == 0 {
        return None;
    }

    Some(CpuTimes {
        total_ticks,
        idle_ticks,
    })
}

fn cpu_util_percent_since_boot(times: CpuTimes) -> Option<f64> {
    if times.total_ticks == 0 {
        return None;
    }

    let busy_ticks = times.total_ticks.saturating_sub(times.idle_ticks);
    let percent = (busy_ticks as f64 / times.total_ticks as f64) * 100.0;
    Some(percent.clamp(0.0, 100.0))
}

fn compute_cpu_util_percent(previous: CpuTimes, current: CpuTimes) -> Option<f64> {
    let total_delta = current.total_ticks.saturating_sub(previous.total_ticks);
    if total_delta == 0 {
        return None;
    }

    let idle_delta = current.idle_ticks.saturating_sub(previous.idle_ticks);
    let busy_delta = total_delta.saturating_sub(idle_delta);
    let percent = (busy_delta as f64 / total_delta as f64) * 100.0;
    Some(percent.clamp(0.0, 100.0))
}

fn read_proc_stat_cpu_times() -> Option<CpuTimes> {
    #[cfg(target_os = "linux")]
    {
        let contents = std::fs::read_to_string("/proc/stat").ok()?;
        let line = contents.lines().find(|raw| raw.starts_with("cpu "))?;
        parse_proc_stat_cpu_line(line)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn read_cpu_util_percent() -> Option<f64> {
    let current = read_proc_stat_cpu_times()?;
    let previous_cell = PREVIOUS_CPU_TIMES.get_or_init(|| Mutex::new(None));
    let mut previous_guard = previous_cell.lock().ok()?;

    let util_percent = match *previous_guard {
        Some(previous) => compute_cpu_util_percent(previous, current),
        None => cpu_util_percent_since_boot(current),
    };

    *previous_guard = Some(current);
    util_percent
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_nvidia_smi_gpu_rows(stdout: &str) -> Vec<NvidiaSmiGpuRow> {
    let mut rows = Vec::new();
    for line in stdout.lines().map(str::trim).filter(|raw| !raw.is_empty()) {
        let mut columns = line.split(',').map(str::trim);
        let Some(index_raw) = columns.next() else {
            continue;
        };
        let Some(uuid_raw) = columns.next() else {
            continue;
        };
        let Some(gpu_util_raw) = columns.next() else {
            continue;
        };
        let Some(vram_used_mib_raw) = columns.next() else {
            continue;
        };
        let Some(vram_total_mib_raw) = columns.next() else {
            continue;
        };

        if uuid_raw.is_empty()
            || uuid_raw.eq_ignore_ascii_case("N/A")
            || gpu_util_raw.eq_ignore_ascii_case("N/A")
            || vram_used_mib_raw.eq_ignore_ascii_case("N/A")
            || vram_total_mib_raw.eq_ignore_ascii_case("N/A")
        {
            continue;
        }

        let Ok(index) = index_raw.parse::<u32>() else {
            continue;
        };
        let Ok(gpu_util_raw_val) = gpu_util_raw.parse::<f64>() else {
            continue;
        };
        if !gpu_util_raw_val.is_finite() {
            continue;
        }
        let Ok(vram_used_mib) = vram_used_mib_raw.parse::<u64>() else {
            continue;
        };
        let Ok(vram_total_mib) = vram_total_mib_raw.parse::<u64>() else {
            continue;
        };

        rows.push(NvidiaSmiGpuRow {
            index,
            uuid: uuid_raw.to_string(),
            snapshot: NvidiaSmiGpuSnapshot {
                gpu_util_percent: gpu_util_raw_val.clamp(0.0, 100.0),
                vram_used_bytes: vram_used_mib.saturating_mul(BYTES_PER_MIB),
                vram_total_bytes: vram_total_mib.saturating_mul(BYTES_PER_MIB),
            },
        });
    }
    rows
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_nvidia_smi_compute_app_rows(stdout: &str) -> Vec<NvidiaSmiComputeAppRow> {
    let mut rows = Vec::new();
    for line in stdout.lines().map(str::trim).filter(|raw| !raw.is_empty()) {
        let mut columns = line.split(',').map(str::trim);
        let Some(pid) = columns.next().and_then(|raw| raw.parse::<u32>().ok()) else {
            continue;
        };
        let Some(gpu_uuid) = columns.next() else {
            continue;
        };
        if gpu_uuid.is_empty() || gpu_uuid.eq_ignore_ascii_case("N/A") {
            continue;
        }

        let vram_bytes = columns
            .next()
            .filter(|raw| !raw.eq_ignore_ascii_case("N/A"))
            .and_then(|raw| raw.parse::<u64>().ok())
            .map(|mib| mib.saturating_mul(BYTES_PER_MIB));

        rows.push(NvidiaSmiComputeAppRow {
            pid,
            gpu_uuid: gpu_uuid.to_string(),
            vram_bytes,
        });
    }
    rows
}

/// Select the GPU row matching this process:
/// 1. The GPU UUID where `pid` appears in `--query-compute-apps` (if present on
///    multiple GPUs, the one where `pid` uses the most VRAM).
/// 2. The first GPU selected by `CUDA_VISIBLE_DEVICES` (by numeric index or UUID/prefix).
/// 3. Fallback to the first available GPU row.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn select_nvidia_smi_gpu_metrics(
    gpu_rows: &[NvidiaSmiGpuRow],
    compute_apps: &[NvidiaSmiComputeAppRow],
    pid: u32,
    cuda_visible_devices: Option<&str>,
) -> Option<SelectedNvidiaSmiMetrics> {
    if gpu_rows.is_empty() {
        return None;
    }

    let mut pid_gpus: Vec<(&str, Option<u64>)> = Vec::new();
    for app in compute_apps.iter().filter(|row| row.pid == pid) {
        if let Some((_, total)) = pid_gpus
            .iter_mut()
            .find(|(uuid, _)| uuid.eq_ignore_ascii_case(&app.gpu_uuid))
        {
            if let Some(bytes) = app.vram_bytes {
                *total = Some(total.unwrap_or(0).saturating_add(bytes));
            }
        } else {
            pid_gpus.push((&app.gpu_uuid, app.vram_bytes));
        }
    }

    let mut best_match: Option<(&NvidiaSmiGpuRow, Option<u64>)> = None;
    for (app_uuid, vram_bytes) in pid_gpus {
        let Some(gpu_row) = gpu_rows
            .iter()
            .find(|row| row.uuid.eq_ignore_ascii_case(app_uuid))
        else {
            continue;
        };
        let replace = match best_match {
            None => true,
            Some((_, current_vram)) => match (current_vram, vram_bytes) {
                (None, Some(_)) => true,
                (Some(curr), Some(next)) => next > curr,
                _ => false,
            },
        };
        if replace {
            best_match = Some((gpu_row, vram_bytes));
        }
    }

    if let Some((gpu_row, process_vram_used_bytes)) = best_match {
        return Some(SelectedNvidiaSmiMetrics {
            snapshot: gpu_row.snapshot,
            process_vram_used_bytes,
        });
    }

    if let Some(selected) = cuda_visible_devices.and_then(|raw| {
        let first = raw
            .split(',')
            .map(str::trim)
            .find(|token| !token.is_empty())?;
        if let Ok(index) = first.parse::<u32>() {
            gpu_rows.iter().find(|row| row.index == index)
        } else {
            let needle = first.to_ascii_lowercase();
            gpu_rows
                .iter()
                .find(|row| row.uuid.eq_ignore_ascii_case(first))
                .or_else(|| {
                    gpu_rows
                        .iter()
                        .find(|row| row.uuid.to_ascii_lowercase().starts_with(&needle))
                })
        }
    }) {
        return Some(SelectedNvidiaSmiMetrics {
            snapshot: selected.snapshot,
            process_vram_used_bytes: None,
        });
    }

    let first = gpu_rows.first()?;
    Some(SelectedNvidiaSmiMetrics {
        snapshot: first.snapshot,
        process_vram_used_bytes: None,
    })
}

/// nvidia-smi hangs when the driver does; a sample then goes without GPU data.
#[cfg(target_os = "linux")]
const NVIDIA_SMI_TIMEOUT: Duration = Duration::from_secs(3);

/// Runs an nvidia-smi query and returns its stdout if it succeeds in time.
#[cfg(target_os = "linux")]
fn nvidia_smi_stdout(command: &mut Command, timeout: Duration) -> Option<String> {
    let output = crate::subprocess::output_with_timeout(command, None, timeout).ok()?;
    if !output.status?.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(target_os = "linux")]
fn query_nvidia_smi_gpu_metrics_with(
    mut build_command: impl FnMut(&[&str]) -> Command,
    pid: u32,
    cuda_visible_devices: Option<&str>,
) -> Option<SelectedNvidiaSmiMetrics> {
    let mut gpu_cmd = build_command(&[
        "--query-gpu=index,uuid,utilization.gpu,memory.used,memory.total",
        "--format=csv,noheader,nounits",
    ]);
    let gpu_stdout = nvidia_smi_stdout(&mut gpu_cmd, NVIDIA_SMI_TIMEOUT)?;
    let gpu_rows = parse_nvidia_smi_gpu_rows(&gpu_stdout);
    if gpu_rows.is_empty() {
        return None;
    }

    let mut apps_cmd = build_command(&[
        "--query-compute-apps=pid,gpu_uuid,used_gpu_memory",
        "--format=csv,noheader,nounits",
    ]);
    let compute_apps = nvidia_smi_stdout(&mut apps_cmd, NVIDIA_SMI_TIMEOUT)
        .map(|stdout| parse_nvidia_smi_compute_app_rows(&stdout))
        .unwrap_or_default();

    select_nvidia_smi_gpu_metrics(&gpu_rows, &compute_apps, pid, cuda_visible_devices)
}

fn query_nvidia_smi_gpu_metrics(pid: u32) -> Option<SelectedNvidiaSmiMetrics> {
    #[cfg(target_os = "linux")]
    {
        let cuda_visible_devices = std::env::var("CUDA_VISIBLE_DEVICES").ok();
        query_nvidia_smi_gpu_metrics_with(
            |args| {
                let mut cmd = Command::new("nvidia-smi");
                cmd.args(args);
                cmd
            },
            pid,
            cuda_visible_devices.as_deref(),
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

/// Takes a sample off the async workers: it reads /proc and runs nvidia-smi.
async fn runtime_performance_sample() -> RuntimePerformanceSample {
    tokio::task::spawn_blocking(collect_runtime_performance_sample)
        .await
        .expect("performance sampling panicked")
}

fn collect_runtime_performance_sample() -> RuntimePerformanceSample {
    let cpu_util_percent = read_cpu_util_percent();

    let mem_total_bytes =
        read_proc_meminfo_kib("MemTotal:").map(|value| value.saturating_mul(1024));
    let mem_available_bytes =
        read_proc_meminfo_kib("MemAvailable:").map(|value| value.saturating_mul(1024));
    let mem_used_bytes = mem_total_bytes
        .zip(mem_available_bytes)
        .map(|(total, available)| total.saturating_sub(available));
    let process_rss_bytes = read_process_rss_kib().map(|value| value.saturating_mul(1024));

    let gpu_metrics = query_nvidia_smi_gpu_metrics(std::process::id());
    let gpu_snapshot = gpu_metrics.map(|metrics| metrics.snapshot);
    let process_vram_used_bytes = gpu_metrics.and_then(|metrics| metrics.process_vram_used_bytes);

    let has_cpu_metrics = cpu_util_percent.is_some();
    let has_memory_metrics = mem_used_bytes.is_some() && mem_total_bytes.is_some();
    let has_gpu_metrics = gpu_snapshot.is_some();
    let has_vram_metrics = gpu_snapshot.is_some();

    let mut metrics = serde_json::Map::new();
    metrics.insert("cpu_util_percent".to_string(), serde_json::Value::Null);
    metrics.insert("gpu_util_percent".to_string(), serde_json::Value::Null);
    metrics.insert("vram_used_bytes".to_string(), serde_json::Value::Null);
    metrics.insert("vram_total_bytes".to_string(), serde_json::Value::Null);
    metrics.insert(
        "process_vram_used_bytes".to_string(),
        serde_json::Value::Null,
    );

    if let Some(value) = cpu_util_percent {
        metrics.insert("cpu_util_percent".to_string(), serde_json::json!(value));
    }

    if let Some(value) = mem_used_bytes {
        metrics.insert("ram_used_bytes".to_string(), serde_json::json!(value));
    }
    if let Some(value) = mem_total_bytes {
        metrics.insert("ram_total_bytes".to_string(), serde_json::json!(value));
    }
    if let Some(value) = process_rss_bytes {
        metrics.insert(
            "process_ram_used_bytes".to_string(),
            serde_json::json!(value),
        );
    }

    if let Some(snapshot) = gpu_snapshot {
        metrics.insert(
            "gpu_util_percent".to_string(),
            serde_json::json!(snapshot.gpu_util_percent),
        );
        metrics.insert(
            "vram_used_bytes".to_string(),
            serde_json::json!(snapshot.vram_used_bytes),
        );
        metrics.insert(
            "vram_total_bytes".to_string(),
            serde_json::json!(snapshot.vram_total_bytes),
        );
    }

    if let Some(value) = process_vram_used_bytes {
        metrics.insert(
            "process_vram_used_bytes".to_string(),
            serde_json::json!(value),
        );
    }

    RuntimePerformanceSample {
        has_cpu_metrics,
        has_memory_metrics,
        has_gpu_metrics,
        has_vram_metrics,
        metrics,
    }
}

fn record_runtime_performance_series_sample(
    state: &AppState,
    timestamp_ms: i64,
    sample: &RuntimePerformanceSample,
) {
    let mut performance_series = match state.inner.performance_series.lock() {
        Ok(guard) => guard,
        Err(err) => {
            warn!(error = %err, "failed to acquire performance series lock");
            return;
        }
    };

    performance_series.push_back(RuntimePerformanceSeriesSample {
        timestamp_ms,
        metrics: sample.metrics.clone(),
    });

    while performance_series.len() > PERFORMANCE_EXPORT_RETENTION_SAMPLES {
        performance_series.pop_front();
    }
}

fn export_runtime_performance_series_rows(state: &AppState) -> Vec<serde_json::Value> {
    let performance_series = match state.inner.performance_series.lock() {
        Ok(guard) => guard,
        Err(err) => {
            warn!(error = %err, "failed to acquire performance series lock");
            return Vec::new();
        }
    };

    if performance_series.is_empty() {
        return Vec::new();
    }

    let mut samples: Vec<RuntimePerformanceSeriesSample> =
        performance_series.iter().cloned().collect();

    if samples.len() == 1 {
        let only = samples[0].clone();
        samples.insert(
            0,
            RuntimePerformanceSeriesSample {
                timestamp_ms: only.timestamp_ms.saturating_sub(1000),
                metrics: only.metrics.clone(),
            },
        );
    }

    samples
        .into_iter()
        .map(|sample| {
            serde_json::json!({
                "timestamp_ms": sample.timestamp_ms,
                "metrics": sample.metrics,
            })
        })
        .collect()
}

fn disabled_performance_envelope() -> serde_json::Value {
    serde_json::json!({
        "status": "disabled",
        "enabled": false,
        "reason": "disabled_by_config",
        "message": "telemetry disabled",
    })
}

fn enabled_performance_envelope(sample: &RuntimePerformanceSample) -> serde_json::Value {
    if sample.has_cpu_metrics
        && sample.has_memory_metrics
        && sample.has_gpu_metrics
        && sample.has_vram_metrics
    {
        serde_json::json!({
            "status": "enabled",
            "enabled": true,
            "reason": "collector_ok",
            "message": "telemetry available",
        })
    } else if sample.has_cpu_metrics
        || sample.has_memory_metrics
        || sample.has_gpu_metrics
        || sample.has_vram_metrics
    {
        serde_json::json!({
            "status": "partial",
            "enabled": true,
            "reason": "limited_metrics",
            "message": "partial telemetry",
        })
    } else {
        serde_json::json!({
            "status": "degraded",
            "enabled": true,
            "reason": "metrics_unavailable",
            "message": "telemetry enabled with limited metrics",
        })
    }
}

async fn get_performance_current(State(state): State<AppState>) -> Json<serde_json::Value> {
    let profiling_enabled = {
        let config = state.inner.config.read().await;
        config.performance.profiling_enabled
    };

    if !profiling_enabled {
        let mut payload = disabled_performance_envelope();
        if let serde_json::Value::Object(ref mut object) = payload {
            object.insert("metrics".to_string(), serde_json::Value::Null);
        }
        return Json(payload);
    }

    let sample = runtime_performance_sample().await;
    let mut payload = enabled_performance_envelope(&sample);
    if let serde_json::Value::Object(ref mut object) = payload {
        object.insert(
            "metrics".to_string(),
            serde_json::Value::Object(sample.metrics),
        );
    }

    Json(payload)
}

async fn get_performance_overview(State(state): State<AppState>) -> Json<serde_json::Value> {
    let profiling_enabled = {
        let config = state.inner.config.read().await;
        config.performance.profiling_enabled
    };

    if !profiling_enabled {
        let mut payload = disabled_performance_envelope();
        if let serde_json::Value::Object(ref mut object) = payload {
            object.insert("metrics".to_string(), serde_json::Value::Null);
        }
        return Json(payload);
    }

    let sample = runtime_performance_sample().await;
    let mut payload = enabled_performance_envelope(&sample);
    if let serde_json::Value::Object(ref mut object) = payload {
        object.insert(
            "metrics".to_string(),
            serde_json::Value::Object(sample.metrics),
        );
    }

    Json(payload)
}

async fn get_performance_export(State(state): State<AppState>) -> Json<serde_json::Value> {
    let profiling_enabled = {
        let config = state.inner.config.read().await;
        config.performance.profiling_enabled
    };

    if !profiling_enabled {
        let mut payload = disabled_performance_envelope();
        if let serde_json::Value::Object(ref mut object) = payload {
            object.insert("series".to_string(), serde_json::json!([]));
        }
        return Json(payload);
    }

    let sample = runtime_performance_sample().await;
    let now_ms = Utc::now().timestamp_millis();
    record_runtime_performance_series_sample(&state, now_ms, &sample);

    let mut payload = enabled_performance_envelope(&sample);
    if let serde_json::Value::Object(ref mut object) = payload {
        let series_rows = export_runtime_performance_series_rows(&state);
        object.insert("series".to_string(), serde_json::Value::Array(series_rows));
    }

    Json(payload)
}

async fn get_performance_capabilities(State(state): State<AppState>) -> Json<serde_json::Value> {
    let profiling_enabled = {
        let config = state.inner.config.read().await;
        config.performance.profiling_enabled
    };

    let mut payload = if profiling_enabled {
        serde_json::json!({
            "status": "enabled",
            "enabled": true,
            "reason": "configured",
            "message": "telemetry enabled",
        })
    } else {
        disabled_performance_envelope()
    };

    if let serde_json::Value::Object(ref mut object) = payload {
        object.insert(
            "supported_statuses".to_string(),
            serde_json::json!(["disabled", "enabled", "degraded", "partial"]),
        );
    }

    Json(payload)
}

async fn api_route_not_found(Path(path): Path<String>) -> AppError {
    AppError::NotFound(format!("api endpoint not found: /api/{path}"))
}

/// Version tag of a config document: a hash of its JSON form, quoted as an
/// HTTP entity tag.
fn config_etag(config: &AppConfig) -> String {
    use sha2::{Digest, Sha256};

    let bytes = serde_json::to_vec(config).unwrap_or_default();
    format!("\"{}\"", hex::encode(Sha256::digest(bytes)))
}

fn with_config_etag(config: AppConfig) -> Response {
    let etag = config_etag(&config);
    ([(axum::http::header::ETAG, etag)], Json(config)).into_response()
}

async fn get_config(State(state): State<AppState>) -> Response {
    let config = state.inner.config.read().await.clone();
    with_config_etag(config)
}

/// Settings are saved as a whole document, so two editors (the Settings form
/// and the desktop language switch) would revert each other. A PUT carrying
/// `If-Match` is applied only to the version it was based on; without the
/// header the write is unconditional, as before.
async fn update_config(
    State(state): State<AppState>,
    through_iroh: Option<axum::Extension<iroh::ThroughIroh>>,
    headers: HeaderMap,
    Json(payload): Json<AppConfig>,
) -> Result<Response, AppError> {
    iroh::refuse_through_iroh(through_iroh)?;
    let _settings = state.inner.settings_lock.lock().await;
    if let Some(if_match) = headers.get(axum::http::header::IF_MATCH) {
        let current = config_etag(&*state.inner.config.read().await);
        if if_match.to_str().ok().map(str::trim) != Some(current.as_str()) {
            return Err(AppError::PreconditionFailed {
                code: ErrorCode::ConfigChanged,
                message: "settings were changed elsewhere; reload them and apply the change again"
                    .into(),
            });
        }
    }
    if payload.iroh.enabled && !state.iroh_password_enabled()? {
        return Err(AppError::BadRequest(
            "Set a worker password before enabling iroh".into(),
        ));
    }
    payload
        .iroh
        .network()
        .map_err(|e| AppError::BadRequest(e.to_string()))?;
    payload
        .auth
        .validate()
        .map_err(|e| AppError::BadRequest(e.to_string()))?;
    payload
        .server
        .validate()
        .map_err(|e| AppError::BadRequest(e.to_string()))?;
    let auth = state
        .inner
        .auth
        .as_ref()
        .map_err(|_| AppError::Internal("Authentication unavailable".into()))?;
    let mut config = state.inner.config.write().await;
    payload.save_to_path(&state.inner.config_path)?;
    auth.reconfigure(payload.auth.clone())?;
    *config = payload.clone();
    drop(config);
    state
        .reconcile_iroh()
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;
    Ok(with_config_etag(payload))
}

async fn create_job(
    State(state): State<AppState>,
    Json(payload): Json<CreateJobRequest>,
) -> Result<(StatusCode, Json<CreateJobResponse>), AppError> {
    let workflow_name = payload
        .workflow_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            workflow_name_from_request(&payload.workflow, DEFAULT_WORKFLOW_NAME_API_JOBS)
        });

    let inferred_params = extract_workflow_input_params(&payload.workflow);
    let params = payload.params.or(inferred_params);

    let workflow = parse_and_validate_workflow(&state, payload.workflow)?;
    let created = create_and_spawn_job(
        &state,
        JobSubmission {
            workflow,
            params,
            workflow_name,
            workflow_source: WORKFLOW_SOURCE_API_JOBS.to_string(),
            rerun_of_job_id: None,
        },
    )?;

    Ok((StatusCode::CREATED, Json(created)))
}

async fn run_workflow_by_name(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<RunWorkflowBody>,
) -> Result<(StatusCode, Json<CreateJobResponse>), AppError> {
    if body.file_paths.is_some() {
        return Err(AppError::Rejected {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            code: None,
            message: "file_paths belongs to POST /api/batch; POST /api/run takes workflow_name \
                      and params"
                .to_string(),
        });
    }
    let payload = body.request;
    let params: Option<HashMap<String, serde_json::Value>> =
        payload.params.map(|params| params.into_iter().collect());
    let idempotency_key =
        IdempotencyKey::from_headers(&headers).map_err(|_| AppError::InvalidIdempotencyKey)?;
    let workflow_name = validate_run_workflow_name(payload.workflow_name.as_deref())
        .map_err(|error| error.with_code(ErrorCode::WorkflowNameInvalid))?;
    let fingerprint = RequestFingerprint::for_run(&workflow_name, params.as_ref())
        .map_err(|_| AppError::Internal("failed to fingerprint run request".to_string()))?;
    if let Some(key) = idempotency_key.as_ref() {
        let persistence = jobs_persistence(&state)?;
        state.ensure_not_shutting_down()?;
        match persistence
            .lookup_idempotent_job(key.as_str(), fingerprint.as_str())
            .map_err(|error| {
                AppError::Internal(format!("failed to inspect idempotent job: {error:#}"))
            })? {
            IdempotentJobLookup::Missing | IdempotentJobLookup::InFlight => {}
            IdempotentJobLookup::Replayed(existing) => {
                if state.is_accepted_idempotent_job(&existing.id) {
                    return Ok((StatusCode::OK, Json(existing)));
                }
            }
            IdempotentJobLookup::Conflict => return Err(AppError::IdempotencyConflict),
            IdempotentJobLookup::Cancelled => return Err(submission_cancelled()),
        }
    }
    let (workflow, workflow_source) = load_run_workflow(&state, &workflow_name).await?;
    let submission = JobSubmission {
        workflow,
        params,
        workflow_name,
        workflow_source: workflow_source.to_string(),
        rerun_of_job_id: None,
    };
    match idempotency_key {
        Some(key) => create_idempotent_job(&state, submission, &key, &fingerprint).await,
        None => create_and_spawn_job(&state, submission)
            .map(|created| (StatusCode::CREATED, Json(created))),
    }
}

/// Checks a saved workflow or preset exactly as `POST /api/run` would before
/// creating a job, so a Controller can learn that a workflow will be rejected
/// before it uploads any input. Workers that predate this route answer 404.
async fn validate_run_workflow(
    State(state): State<AppState>,
    Json(payload): Json<RunWorkflowRequest>,
) -> Result<StatusCode, AppError> {
    let workflow_name = validate_run_workflow_name(payload.workflow_name.as_deref())
        .map_err(|error| error.with_code(ErrorCode::WorkflowNameInvalid))?;
    load_run_workflow(&state, &workflow_name).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Resolves, reads and validates the workflow `POST /api/run` would execute.
async fn load_run_workflow(
    state: &AppState,
    workflow_name: &str,
) -> Result<(PipelineGraph, &'static str), AppError> {
    let resolved = resolve_run_workflow_file(state, workflow_name).await?;

    let workflow_document = std::fs::read_to_string(&resolved.path).map_err(|e| {
        AppError::Internal(format!("failed to read workflow: {e}"))
            .with_code(ErrorCode::WorkflowUnreadable)
    })?;
    let parsed_document: serde_json::Value =
        serde_json::from_str(&workflow_document).map_err(|e| {
            AppError::BadRequest(format!("invalid JSON: {e}")).with_code(ErrorCode::WorkflowInvalid)
        })?;
    let workflow_value = parsed_document
        .get("workflow")
        .cloned()
        .unwrap_or(parsed_document);

    let workflow = parse_and_validate_workflow(state, workflow_value)
        .map_err(|error| error.with_code(ErrorCode::WorkflowInvalid))?;
    Ok((workflow, resolved.workflow_source))
}

fn parse_and_validate_workflow(
    state: &AppState,
    workflow_json: serde_json::Value,
) -> Result<PipelineGraph, AppError> {
    let workflow: PipelineGraph =
        serde_json::from_value(workflow_json).map_err(|e| AppError::BadRequest(e.to_string()))?;
    validate_workflow(state, &workflow)?;
    Ok(workflow)
}

/// The checks every submission passes before it becomes a job.
fn validate_workflow(state: &AppState, workflow: &PipelineGraph) -> Result<(), AppError> {
    workflow
        .validate(&state.inner.node_registry)
        .and_then(|()| validate_video_workflow(workflow, &state.inner.node_registry))
        .and_then(|()| validate_workflow_encoders(workflow))
        .map_err(|e| AppError::BadRequest(format!("workflow validation failed: {e:#}")))
}

struct JobSubmission {
    workflow: PipelineGraph,
    params: Option<HashMap<String, serde_json::Value>>,
    workflow_name: String,
    workflow_source: String,
    rerun_of_job_id: Option<String>,
}

fn create_and_spawn_job(
    state: &AppState,
    submission: JobSubmission,
) -> Result<CreateJobResponse, AppError> {
    let mut admission = state.admit_jobs(1)?;
    let (job, response) = prepare_job(submission);
    admission.register_creating_ids([job.id.clone()]);
    state
        .job_store()
        .and_then(|store| store.insert_admitting_job(&job))
        .map_err(|error| AppError::Internal(format!("failed to persist new job: {error:#}")))?;
    state.commit_admitted_jobs(admission, vec![job])?;
    Ok(response)
}

async fn create_idempotent_job(
    state: &AppState,
    submission: JobSubmission,
    key: &IdempotencyKey,
    fingerprint: &RequestFingerprint,
) -> Result<(StatusCode, Json<CreateJobResponse>), AppError> {
    let _key_guard = state.lock_idempotency_key(key.as_str()).await;
    let persistence = jobs_persistence(state)?;

    let mut admission = match state.admit_jobs(1) {
        Ok(admission) => admission,
        Err(queue_err) => {
            if !state
                .inner
                .shutting_down
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                match persistence
                    .lookup_idempotent_job(key.as_str(), fingerprint.as_str())
                    .map_err(|error| {
                        AppError::Internal(format!("failed to inspect idempotent job: {error:#}"))
                    })? {
                    IdempotentJobLookup::Missing | IdempotentJobLookup::InFlight => {}
                    IdempotentJobLookup::Replayed(existing) => {
                        if state.is_accepted_idempotent_job(&existing.id) {
                            return Ok((StatusCode::OK, Json(existing)));
                        }
                    }
                    IdempotentJobLookup::Conflict => return Err(AppError::IdempotencyConflict),
                    IdempotentJobLookup::Cancelled => return Err(submission_cancelled()),
                }
            }
            return Err(queue_err);
        }
    };

    let (job, response) = prepare_job(submission);
    admission.register_creating_ids([job.id.clone()]);
    match persistence
        .claim_idempotent_job(key.as_str(), fingerprint.as_str(), &job)
        .map_err(|error| {
            AppError::Internal(format!("failed to persist idempotent job: {error:#}"))
        })? {
        IdempotentJobClaim::Created => {
            #[cfg(test)]
            state.run_after_job_claim_hook(&job.id);
            state.commit_admitted_jobs(admission, vec![job])?;
            Ok((StatusCode::CREATED, Json(response)))
        }
        IdempotentJobClaim::Replayed(existing) => {
            drop(admission);
            if !state.is_accepted_idempotent_job(&existing.id) {
                state.ensure_not_shutting_down()?;
                // For example, its stored row could not be decoded at startup.
                return Err(AppError::Internal(
                    "the job for this idempotency key is stored but not loaded".to_owned(),
                )
                .with_code(ErrorCode::JobStoreUnavailable));
            }
            Ok((StatusCode::OK, Json(existing)))
        }
        IdempotentJobClaim::InFlight => {
            drop(admission);
            Err(
                AppError::ServiceUnavailable("idempotent job submission is in progress".to_owned())
                    .with_code(ErrorCode::ShuttingDown),
            )
        }
        IdempotentJobClaim::Conflict => Err(AppError::IdempotencyConflict),
        IdempotentJobClaim::Cancelled => {
            drop(admission);
            Err(submission_cancelled())
        }
    }
}

/// The refusal of a run whose idempotency key a client cancelled before any
/// job was created for it.
fn submission_cancelled() -> AppError {
    AppError::Conflict {
        code: ErrorCode::SubmissionCancelled,
        message: "the submission with this idempotency key was cancelled".to_owned(),
    }
}

fn jobs_persistence(state: &AppState) -> Result<&JobsPersistence, AppError> {
    state
        .inner
        .jobs_persistence
        .as_ref()
        .map_err(|e| AppError::Internal(e.clone()).with_code(ErrorCode::JobStoreUnavailable))
}

fn prepare_job(submission: JobSubmission) -> (Job, CreateJobResponse) {
    let id = Uuid::new_v4().to_string();
    let now = Utc::now();
    let cancel_token = CancellationToken::new();
    let job = Job {
        id: id.clone(),
        status: JobStatus::Queued,
        workflow: submission.workflow,
        created_at: now,
        started_at: None,
        completed_at: None,
        progress: None,
        error: None,
        cancel_token,
        params: submission.params,
        workflow_name: submission.workflow_name,
        workflow_source: submission.workflow_source,
        rerun_of_job_id: submission.rerun_of_job_id,
        cancel_request: None,
    };
    let response = CreateJobResponse {
        id,
        status: JobStatus::Queued.into(),
        created_at: now,
    };
    (job, response)
}

struct ResolvedWorkflowFile {
    path: PathBuf,
    workflow_source: &'static str,
}

async fn resolve_run_workflow_file(
    state: &AppState,
    workflow_name: &str,
) -> Result<ResolvedWorkflowFile, AppError> {
    let filename = format!("{workflow_name}.json");
    sanitize_workflow_filename(&filename)
        .map_err(|error| error.with_code(ErrorCode::WorkflowNameInvalid))?;

    let workflows_dir = state.resolve_workflows_dir().await;
    if let Some(path) = find_exact_entry(&workflows_dir, &filename).await {
        return Ok(ResolvedWorkflowFile {
            path,
            workflow_source: WORKFLOW_SOURCE_API_RUN_WORKFLOWS,
        });
    }

    let presets_dir = state.inner.config.read().await.paths.resolved_presets_dir();
    if let Some(path) = find_exact_entry(&presets_dir, &filename).await {
        return Ok(ResolvedWorkflowFile {
            path,
            workflow_source: WORKFLOW_SOURCE_API_RUN_PRESETS,
        });
    }

    Err(
        AppError::NotFound(format!("workflow not found: {workflow_name}"))
            .with_code(ErrorCode::WorkflowNotFound),
    )
}

/// The entry of `dir` named exactly `filename`. `Path::exists` also matches
/// a differently cased name on a case-insensitive filesystem, where running
/// the preset `anime` would pick a saved `Anime.json` instead.
async fn find_exact_entry(dir: &StdPath, filename: &str) -> Option<PathBuf> {
    let mut entries = tokio::fs::read_dir(dir).await.ok()?;
    let mut names = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        names.push(entry.file_name());
    }
    has_exact_name(names, filename).then(|| dir.join(filename))
}

fn has_exact_name(names: impl IntoIterator<Item = std::ffi::OsString>, filename: &str) -> bool {
    names.into_iter().any(|name| name == filename)
}

fn validate_run_workflow_name(raw_name: Option<&str>) -> Result<String, AppError> {
    let workflow_name = raw_name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| AppError::BadRequest("workflow_name is required".to_string()))?;

    if workflow_name.ends_with(".json") {
        return Err(AppError::BadRequest(
            "workflow_name must not include .json suffix".to_string(),
        ));
    }

    if workflow_name.contains('/')
        || workflow_name.contains('\\')
        || files::path::has_windows_drive_prefix(workflow_name)
    {
        return Err(AppError::BadRequest(
            "workflow_name must not contain path separators".to_string(),
        ));
    }

    if has_ntfs_stream_colon(workflow_name) {
        return Err(AppError::BadRequest(
            "workflow_name must not contain ':'".to_string(),
        ));
    }

    if workflow_name.contains("..") {
        return Err(AppError::BadRequest(
            "workflow_name must not contain '..'".to_string(),
        ));
    }

    Ok(workflow_name.to_string())
}

async fn create_batch(
    State(state): State<AppState>,
    Json(payload): Json<BatchRequest>,
) -> Result<(StatusCode, Json<BatchResponse>), AppError> {
    if payload.file_paths.is_empty() {
        return Err(AppError::BadRequest(
            "file_paths must not be empty".to_string(),
        ));
    }

    // A batch the queue can never hold is refused before any per-entry work.
    if payload.file_paths.len() > MAX_ACTIVE_JOBS {
        return Err(AppError::ServiceUnavailable(format!(
            "batch of {} files exceeds the job queue limit of {MAX_ACTIVE_JOBS}",
            payload.file_paths.len()
        ))
        .with_code(ErrorCode::QueueFull));
    }

    let base_workflow: serde_json::Value = payload.workflow;
    let workflow_name = workflow_name_from_request(&base_workflow, DEFAULT_WORKFLOW_NAME_API_BATCH);

    // Prepare every entry before starting any, so one bad file rejects the
    // whole batch instead of leaving the earlier jobs running behind a 400.
    let mut prepared = Vec::with_capacity(payload.file_paths.len());
    // Every entry runs the same workflow, so an output path that does not
    // depend on the input is shared by all of them. Outputs known now are
    // claimed now; a job claims a computed one before it writes anything.
    let batch_outputs = Arc::new(BatchOutputClaims::new(
        payload.file_paths.iter().map(PathBuf::from),
    ));
    let cwd = std::env::current_dir().map_err(|error| {
        AppError::Internal(format!("failed to read working directory: {error}"))
    })?;

    for file_path in &payload.file_paths {
        let mut wf = base_workflow.clone();
        if let Some(nodes) = wf.get_mut("nodes").and_then(|n| n.as_array_mut()) {
            for node in nodes.iter_mut() {
                let node_type = node.get("node_type").and_then(|t| t.as_str());
                match node_type {
                    Some("VideoInput") => {
                        if let Some(params) = node.get_mut("params").and_then(|p| p.as_object_mut())
                        {
                            params.insert(
                                "path".to_string(),
                                serde_json::Value::String(file_path.clone()),
                            );
                        }
                    }
                    Some("WorkflowInput") => {
                        if let Some(params) = node.get_mut("params").and_then(|p| p.as_object_mut())
                        {
                            if let Some(ports_arr) =
                                params.get("ports").and_then(|v| v.as_array()).cloned()
                            {
                                for port in ports_arr {
                                    let port_name = port
                                        .get("name")
                                        .and_then(|n| n.as_str())
                                        .unwrap_or_default();
                                    let port_type = port
                                        .get("port_type")
                                        .and_then(|t| t.as_str())
                                        .unwrap_or_default();

                                    if port_type != "Path" || port_name.is_empty() {
                                        continue;
                                    }

                                    let name_lower = port_name.to_lowercase();
                                    if name_lower.contains("input")
                                        || name_lower == "input"
                                        || name_lower == "path"
                                    {
                                        params.insert(
                                            port_name.to_string(),
                                            serde_json::Value::String(file_path.clone()),
                                        );
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        let static_outputs = staged_outputs::output_paths_in(&wf, None, &cwd);
        let workflow: PipelineGraph =
            parse_and_validate_workflow(&state, wf).map_err(|error| match error {
                AppError::BadRequest(message) => {
                    AppError::BadRequest(format!("batch entry '{file_path}': {message}"))
                }
                other => other,
            })?;

        let (job, response) = prepare_job(JobSubmission {
            workflow,
            params: None,
            workflow_name: workflow_name.clone(),
            workflow_source: WORKFLOW_SOURCE_API_BATCH.to_string(),
            rerun_of_job_id: None,
        });
        for output in &static_outputs {
            batch_outputs.claim(&job.id, output).map_err(|error| {
                AppError::BadRequest(format!("batch entry '{file_path}': {error:#}"))
            })?;
        }
        prepared.push((file_path, job, response));
    }

    let mut admission = state.admit_jobs(prepared.len())?;
    admission.register_creating_ids(prepared.iter().map(|(_, job, _)| job.id.clone()));
    // Persist all jobs before spawning any; on a storage failure remove the
    // ones already stored so the batch leaves nothing behind.
    for (index, (_, job, _)) in prepared.iter().enumerate() {
        if let Err(error) = state
            .job_store()
            .and_then(|store| store.insert_admitting_job(job))
        {
            if let Ok(persistence) = &state.inner.jobs_persistence {
                for (_, stored, _) in &prepared[..index] {
                    if let Err(rollback_error) = persistence.delete_job(&stored.id) {
                        error!(
                            job_id = %stored.id,
                            error = ?rollback_error,
                            "Failed to roll back persisted batch job"
                        );
                    }
                }
            }
            return Err(AppError::Internal(format!(
                "failed to persist new job: {error:#}"
            )));
        }
    }

    let mut jobs = Vec::with_capacity(prepared.len());
    let mut batch_meta = Vec::with_capacity(prepared.len());
    for (file_path, job, response) in prepared {
        state
            .inner
            .batch_outputs
            .insert(job.id.clone(), Arc::clone(&batch_outputs));
        jobs.push(job);
        batch_meta.push((file_path, response.id));
    }
    if let Err(error) = state.commit_admitted_jobs(admission, jobs) {
        for (_, id) in &batch_meta {
            state.inner.batch_outputs.remove(id);
        }
        return Err(error);
    }

    let mut job_ids = Vec::with_capacity(batch_meta.len());
    for (file_path, id) in batch_meta {
        info!(job_id = %id, file_path = %file_path, "Batch job created");
        job_ids.push(id);
    }

    let total = job_ids.len();
    Ok((StatusCode::CREATED, Json(BatchResponse { job_ids, total })))
}

async fn list_jobs(State(state): State<AppState>) -> Json<Vec<JobResponse>> {
    let jobs: Vec<JobResponse> = state
        .inner
        .jobs
        .iter()
        .map(|entry| job_to_response(entry.value()))
        .collect();
    Json(jobs)
}

async fn get_job(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<JobResponse>, AppError> {
    let job = state
        .inner
        .jobs
        .get(&id)
        .ok_or_else(|| AppError::NotFound(format!("job not found: {id}")))?;

    Ok(Json(job_to_response(job.value())))
}

/// The job a `POST /api/run` with this `Idempotency-Key` created, without
/// creating one (protocol 2). A Controller that lost the answer to a
/// submission asks this to learn whether the job exists; 404 with code
/// `job_not_found` means no run with the key was accepted.
async fn get_job_by_idempotency_key(
    State(state): State<AppState>,
    Path(key): Path<String>,
) -> Result<Json<CreateJobResponse>, AppError> {
    let key = IdempotencyKey::parse(&key).map_err(|_| AppError::InvalidIdempotencyKey)?;
    let _key_guard = state.lock_idempotency_key(key.as_str()).await;
    jobs_persistence(&state)?
        .idempotent_job(key.as_str())
        .map_err(|error| {
            AppError::Internal(format!("failed to look up idempotent job: {error:#}"))
        })?
        .filter(|existing| state.is_accepted_idempotent_job(&existing.id))
        .map(Json)
        .ok_or_else(|| {
            AppError::NotFound("no job was created with this idempotency key".to_owned())
                .with_code(ErrorCode::JobNotFound)
        })
}

/// Cancels the submission with this `Idempotency-Key`. When a run with the
/// key was already accepted, answers its job like the `GET` does and changes
/// nothing; the client cancels the job itself. Otherwise records the key and
/// answers 204: a `POST /api/run` with it that arrives later, for example one
/// a crashed Controller left in flight, is refused with 409
/// `submission_cancelled` and creates no job.
async fn cancel_idempotency_key(
    State(state): State<AppState>,
    Path(key): Path<String>,
) -> Result<Response, AppError> {
    let key = IdempotencyKey::parse(&key).map_err(|_| AppError::InvalidIdempotencyKey)?;
    state.ensure_not_shutting_down()?;
    let persistence = jobs_persistence(&state)?;
    let _key_guard = state.lock_idempotency_key(key.as_str()).await;
    match persistence
        .cancel_idempotency_key(key.as_str(), |job_id| {
            state.is_accepted_idempotent_job(job_id)
        })
        .map_err(|error| {
            AppError::Internal(format!("failed to cancel idempotency key: {error:#}"))
        })? {
        IdempotencyKeyCancellation::Accepted(existing) => {
            Ok((StatusCode::OK, Json(existing)).into_response())
        }
        IdempotencyKeyCancellation::Fenced => Ok(StatusCode::NO_CONTENT.into_response()),
    }
}

async fn rerun_job(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<CreateJobResponse>), AppError> {
    let (workflow, params, workflow_name, workflow_source) = {
        let source_job = state
            .inner
            .jobs
            .get(&id)
            .ok_or_else(|| AppError::NotFound(format!("job not found: {id}")))?;

        if source_job.status == JobStatus::Completed {
            return Err(AppError::BadRequest(format!(
                "{RERUN_COMPLETED_REJECTION}: {id}"
            )));
        }

        (
            source_job.workflow.clone(),
            source_job.params.clone(),
            source_job.workflow_name.clone(),
            source_job.workflow_source.clone(),
        )
    };
    // The stored workflow may predate this build (removed node types, encoder
    // changes), so it is checked like a new submission.
    validate_workflow(&state, &workflow)?;

    let created = create_and_spawn_job(
        &state,
        JobSubmission {
            workflow,
            params,
            workflow_name,
            workflow_source,
            rerun_of_job_id: Some(id),
        },
    )?;

    Ok((StatusCode::CREATED, Json(created)))
}

enum ActiveDeleteAction {
    /// Already transitioning to terminal (`committing` or `pending`).
    AlreadyFinishing { has_unpersisted_retry: bool },
    /// Active job marked cancelled in memory; persist the cancel metadata conditionally.
    RequestCancel(CancelRequest),
}

/// Asks a queued or running job to stop, as `DELETE /api/jobs/{id}` and
/// `POST /api/jobs/{id}/cancel` do. Returns false when no such job is active:
/// it is unknown or already finished.
fn cancel_active_job(state: &AppState, persistence: &JobsPersistence, id: &str) -> bool {
    // Inspect active jobs without holding any DashMap shard guard across SQLite I/O.
    let active_action = {
        match state.inner.jobs.get_mut(id) {
            Some(mut job) if !job.status.is_terminal() => {
                let (is_committing, has_unpersisted_retry) = {
                    let guard = state
                        .inner
                        .unpersisted_terminal
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    (
                        guard.committing.contains(id),
                        guard.pending.contains_key(id),
                    )
                };
                if is_committing || has_unpersisted_retry {
                    Some(ActiveDeleteAction::AlreadyFinishing {
                        has_unpersisted_retry,
                    })
                } else {
                    job.request_cancel(CancelReason::User);
                    let request = job
                        .cancel_request
                        .expect("request_cancel populates cancel_request on non-terminal job");
                    Some(ActiveDeleteAction::RequestCancel(request))
                }
            }
            _ => None,
        }
    };

    if let Some(action) = active_action {
        match action {
            ActiveDeleteAction::AlreadyFinishing {
                has_unpersisted_retry,
            } => {
                if has_unpersisted_retry {
                    state.write_unpersisted_terminal_states();
                }
                return true;
            }
            ActiveDeleteAction::RequestCancel(request) => {
                // Conditional SQL update on active rows only: never overwrites
                // a concurrent terminal transition in `jobs.db`.
                if let Err(err) = persistence.record_cancel_request(id, &request) {
                    error!(job_id = %id, error = ?err, "Failed to persist cancel request");
                }
                info!(job_id = %id, "Job cancellation requested");
                return true;
            }
        }
    }
    false
}

/// Cancels a queued or running job and never deletes anything, unlike
/// `DELETE /api/jobs/{id}`, which deletes the history of a job that finished
/// in the meantime. A finished job answers 409 `job_already_terminal`.
async fn cancel_job(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, AppError> {
    let persistence = jobs_persistence(&state)?;
    if cancel_active_job(&state, persistence, &id) {
        return Ok(StatusCode::NO_CONTENT);
    }
    if state.inner.jobs.contains_key(&id) {
        return Err(AppError::Conflict {
            code: ErrorCode::JobAlreadyTerminal,
            message: format!("job {id} has already finished; there is nothing to cancel"),
        });
    }
    Err(AppError::NotFound(format!("job not found: {id}")).with_code(ErrorCode::JobNotFound))
}

/// Deletes a finished job's history, or cancels a queued or running job.
///
/// A cancelled job is not removed: it keeps its status and the GPU permit
/// until its executor exits, then becomes `cancelled`. Deleting it again after
/// that removes its history. Both answer 204, so clients that treat this route
/// as "cancel" keep working.
async fn delete_job_history(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, AppError> {
    let persistence = jobs_persistence(&state)?;
    if cancel_active_job(&state, persistence, &id) {
        return Ok(StatusCode::NO_CONTENT);
    }

    // Serialize terminal/unloaded history deletions without holding a DashMap
    // guard across blocking SQLite I/O.
    let _delete_guard = state.inner.job_delete_lock.lock().await;
    let in_memory_terminal = state
        .inner
        .jobs
        .get(&id)
        .map(|job| job.status.is_terminal());

    match in_memory_terminal {
        None => {
            if state.is_creating_job(&id) {
                return Err(AppError::NotFound(format!("job not found: {id}")));
            }
            // A row that could not be loaded at startup is not listed, but it
            // can still be removed. Pre-acceptance `admitting` rows are guarded
            // both in memory (`creating_ids`) and in SQL (`status != 'admitting'`).
            let rows = persistence.delete_unloaded_job(&id).map_err(|e| {
                AppError::Internal(format!("failed to delete job history row: {e:#}"))
            })?;
            if rows == 0 {
                return Err(AppError::NotFound(format!("job not found: {id}")));
            }
            info!(job_id = %id, "Unloadable job history row deleted");
            Ok(StatusCode::NO_CONTENT)
        }
        Some(true) => {
            let rows = persistence.delete_job_history(&id).map_err(|e| {
                AppError::Internal(format!("failed to delete job history row: {e:#}"))
            })?;
            if rows != 1 {
                return Err(AppError::Internal(format!(
                    "expected exactly one persisted row deleted for job {id}, deleted {rows}"
                )));
            }
            state.inner.jobs.remove(&id);
            state.clear_terminal_tracking(&id);
            state.inner.progress_senders.remove(&id);
            info!(job_id = %id, "Job history row deleted");
            Ok(StatusCode::NO_CONTENT)
        }
        Some(false) => Ok(StatusCode::NO_CONTENT),
    }
}

async fn job_ws(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, AppError> {
    if !state.inner.jobs.contains_key(&id) {
        return Err(AppError::NotFound(format!("job not found: {id}")));
    }

    let rx = state
        .inner
        .progress_senders
        .get(&id)
        .map(|sender| sender.subscribe())
        .ok_or_else(|| AppError::NotFound(format!("no progress channel for job: {id}")))?;
    // Read after subscribing, so a value recorded in between is sent twice
    // (harmless, the client keeps the latest per node) rather than lost.
    let replay: Vec<JobWsEvent> = state
        .inner
        .debug_values
        .get(&id)
        .map(|values| values.values().cloned().collect())
        .unwrap_or_default();

    Ok(ws.on_upgrade(move |socket| handle_ws(socket, rx, replay)))
}

async fn handle_ws(
    socket: WebSocket,
    rx: broadcast::Receiver<JobWsEvent>,
    replay: Vec<JobWsEvent>,
) {
    handle_ws_with(socket, rx, replay, Duration::from_secs(15)).await;
}

async fn handle_ws_with<S>(
    mut socket: S,
    mut rx: broadcast::Receiver<JobWsEvent>,
    replay: Vec<JobWsEvent>,
    send_timeout: Duration,
) where
    S: futures_util::Sink<Message, Error = axum::Error>
        + futures_util::Stream<Item = std::result::Result<Message, axum::Error>>
        + Unpin,
{
    use futures_util::{SinkExt, StreamExt};

    for event in replay {
        let Ok(json) = serde_json::to_string(&event) else {
            continue;
        };
        if !matches!(
            tokio::time::timeout(send_timeout, socket.send(Message::Text(json.into()))).await,
            Ok(Ok(()))
        ) {
            return;
        }
    }
    loop {
        tokio::select! {
            result = rx.recv() => {
                match result {
                    Ok(update) => {
                        let json = match serde_json::to_string(&update) {
                            Ok(j) => j,
                            Err(_) => break,
                        };
                        if !matches!(
                            tokio::time::timeout(send_timeout, socket.send(Message::Text(json.into()))).await,
                            Ok(Ok(()))
                        ) {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        warn!("WebSocket receiver lagged by {n} messages");
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        break;
                    }
                }
            }
            msg = socket.next() => {
                match msg {
                    Some(Ok(Message::Close(_))) | None => break,
                    _ => {}
                }
            }
        }
    }
}

async fn list_nodes() -> Json<Vec<NodeDescriptor>> {
    Json(all_node_descriptors())
}

/// Models are discovered from the configured `models_dir` on every request so
/// newly added files and `models_dir` changes take effect without a restart.
async fn list_models(State(state): State<AppState>) -> Json<Vec<ModelEntry>> {
    let models_dir = state.inner.config.read().await.paths.resolved_models_dir();
    let mut registry = ModelRegistry::with_builtin_models(models_dir);
    if let Err(err) = registry.discover() {
        warn!(error = %err, "Failed to discover models on disk");
    }
    Json(registry.list().to_vec())
}

async fn inspect_model(
    State(state): State<AppState>,
    Path(filename): Path<String>,
) -> Result<Json<ModelInspection>, AppError> {
    inspect_model_with(state, filename, model_inspect::inspect_onnx).await
}

async fn inspect_model_with<F>(
    state: AppState,
    filename: String,
    inspect: F,
) -> Result<Json<ModelInspection>, AppError>
where
    F: FnOnce(&StdPath) -> Result<ModelInspection> + Send + 'static,
{
    model_inspect::sanitize_model_filename(&filename)
        .map_err(|e| AppError::BadRequest(e.to_string()))?;

    let models_dir = state.inner.config.read().await.paths.resolved_models_dir();
    let path = models_dir.join(&filename);

    if !path.is_file() {
        return Err(AppError::NotFound(format!("model not found: {filename}")));
    }

    let inspection = tokio::task::spawn_blocking(move || inspect(&path))
        .await
        .map_err(|e| AppError::Internal(format!("task join error: {e}")))?
        .map_err(|e| AppError::Internal(format!("failed to inspect model: {e}")))?;

    Ok(Json(inspection))
}

/// Presets are read from the configured `presets_dir` on every request: the
/// same live lookup `/api/run` resolves preset names against, so the list
/// cannot drift from what runs after `presets_dir` changes.
async fn list_presets(State(state): State<AppState>) -> Json<Vec<PresetResponse>> {
    let presets_dir = state.inner.config.read().await.paths.resolved_presets_dir();
    let mut presets: Vec<PresetResponse> = load_builtin_presets(&presets_dir)
        .into_iter()
        .map(|(id, preset)| PresetResponse {
            id,
            name: preset.name,
            description: preset.description,
            workflow: preset.workflow,
        })
        .collect();
    presets.sort_by(|a, b| a.id.cmp(&b.id));
    Json(presets)
}

// ---------------------------------------------------------------------------
// Workflow CRUD (user-saved workflows on disk)
// ---------------------------------------------------------------------------

/// On Windows a `:` in a file name addresses an NTFS alternate data stream
/// (`anime: 2x.json` writes stream ` 2x.json` of file `anime`).
fn has_ntfs_stream_colon(name: &str) -> bool {
    cfg!(windows) && name.contains(':')
}

/// Sanitize a workflow filename: reject path separators, drive prefixes,
/// `..`, empty names, and on Windows any `:`.
fn sanitize_workflow_filename(filename: &str) -> Result<(), AppError> {
    let trimmed = filename.trim();
    if trimmed.is_empty() {
        return Err(AppError::BadRequest("filename must not be empty".into()));
    }
    if trimmed.contains('/')
        || trimmed.contains('\\')
        || files::path::has_windows_drive_prefix(trimmed)
    {
        return Err(AppError::BadRequest(
            "filename must not contain path separators".into(),
        ));
    }
    if has_ntfs_stream_colon(trimmed) {
        return Err(AppError::BadRequest("filename must not contain ':'".into()));
    }
    if trimmed.contains("..") {
        return Err(AppError::BadRequest(
            "filename must not contain '..'".into(),
        ));
    }
    Ok(())
}

async fn list_workflows(State(state): State<AppState>) -> Json<Vec<WorkflowEntry>> {
    let dir = state.resolve_workflows_dir().await;

    let mut entries = Vec::new();
    if let Ok(read_dir) = std::fs::read_dir(dir) {
        for entry in read_dir.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            if let Ok(contents) = std::fs::read_to_string(&path) {
                if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&contents) {
                    let name = parsed
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let description = parsed
                        .get("description")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let workflow = parsed.get("workflow").cloned().unwrap_or_default();
                    let has_interface = workflow
                        .get("interface")
                        .and_then(|i| i.get("inputs"))
                        .and_then(|arr| arr.as_array())
                        .is_some_and(|a| !a.is_empty());
                    let filename = path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string();
                    entries.push(WorkflowEntry {
                        filename,
                        name,
                        description,
                        workflow,
                        has_interface,
                    });
                }
            }
        }
    }
    entries.sort_by_key(|a| a.name.to_lowercase());
    Json(entries)
}

#[cfg(unix)]
fn parse_proc_status_umask(status: &str) -> Option<u32> {
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Umask:") {
            let raw = rest.trim();
            if !raw.is_empty() {
                return u32::from_str_radix(raw, 8).ok().map(|mask| mask & 0o777);
            }
        }
    }
    None
}

#[cfg(unix)]
fn default_new_workflow_mode() -> u32 {
    #[cfg(target_os = "linux")]
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        if let Some(umask) = parse_proc_status_umask(&status) {
            return 0o666 & !umask;
        }
    }
    0o600
}

/// Creates `path` with `bytes`, failing with `AlreadyExists` instead of
/// replacing a file that is already there. The file appears only once it is
/// complete, so an interrupted write leaves no empty or partial workflow that
/// would make every retry fail with `workflow_exists`.
fn write_new_workflow_file(path: &StdPath, bytes: &[u8]) -> std::io::Result<()> {
    stage_workflow_file(path, bytes)?
        .persist_noclobber(path)
        .map_err(|error| error.error)?;
    Ok(())
}

/// Replaces a saved workflow by writing a hidden file beside it and renaming
/// it over the old one, so a failed or interrupted write keeps the old file.
fn replace_workflow_file(path: &StdPath, bytes: &[u8]) -> std::io::Result<()> {
    stage_workflow_file(path, bytes)?
        .persist(path)
        .map_err(|error| error.error)?;
    Ok(())
}

/// Writes and syncs `bytes` to a hidden file beside `path`, with the mode of
/// the file at `path` or, when there is none, the mode of a new file. The
/// staging file is removed if it is dropped before being persisted.
fn stage_workflow_file(path: &StdPath, bytes: &[u8]) -> std::io::Result<tempfile::NamedTempFile> {
    use std::io::Write;

    let parent = path.parent().unwrap_or_else(|| StdPath::new("."));
    let mut builder = tempfile::Builder::new();
    // No `.json` suffix, so the workflow list never shows the staging file.
    // Default `tempfile` permissions keep the staging file private (0600 on Unix)
    // while contents are written.
    builder.prefix(".videnoa-save.").suffix(".videnoa-save");
    let mut staged = builder.tempfile_in(parent)?;
    staged.write_all(bytes)?;
    staged.as_file().sync_all()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = match std::fs::metadata(path) {
            Ok(meta) => meta.permissions().mode() & 0o777,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => default_new_workflow_mode(),
            Err(err) => return Err(err),
        };
        staged
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(mode))?;
    }
    Ok(staged)
}

async fn save_workflow(
    State(state): State<AppState>,
    Json(payload): Json<SaveWorkflowRequest>,
) -> Result<(StatusCode, Json<WorkflowEntry>), AppError> {
    let trimmed = payload.name.trim().to_string();
    if trimmed.is_empty() {
        return Err(AppError::BadRequest(
            "workflow name must not be empty".into(),
        ));
    }
    if trimmed.contains('/') || trimmed.contains('\\') {
        return Err(AppError::BadRequest(
            "workflow name must not contain path separators".into(),
        ));
    }
    if has_ntfs_stream_colon(&trimmed) {
        return Err(AppError::BadRequest(
            "workflow name must not contain ':'".into(),
        ));
    }
    if trimmed.contains("..") {
        return Err(AppError::BadRequest(
            "workflow name must not contain '..'".into(),
        ));
    }

    let filename = match payload.filename.as_deref() {
        Some(filename) => {
            sanitize_workflow_filename(filename)?;
            if filename.trim() != filename || !filename.ends_with(".json") {
                return Err(AppError::BadRequest(
                    "filename must be a saved workflow's .json file name".into(),
                ));
            }
            filename.to_string()
        }
        None if trimmed.ends_with(".json") => trimmed.clone(),
        None => format!("{trimmed}.json"),
    };

    sanitize_workflow_filename(&filename)?;

    // `/api/run` resolves a name in `workflows_dir` before `presets_dir`, so a
    // saved workflow with a preset's run name would silently replace it.
    let presets_dir = state.inner.config.read().await.paths.resolved_presets_dir();
    if presets_dir.join(&filename).exists() {
        let run_name = filename.trim_end_matches(".json");
        return Err(AppError::Conflict {
            code: ErrorCode::WorkflowNameIsPreset,
            message: format!(
                "'{run_name}' is the run name of a preset; save the workflow under another name"
            ),
        });
    }

    let dir = state.resolve_workflows_dir().await;

    std::fs::create_dir_all(&dir)
        .map_err(|e| AppError::Internal(format!("failed to create workflows dir: {e}")))?;

    let doc = serde_json::json!({
        "name": trimmed,
        "description": payload.description,
        "workflow": crate::graph::versioned_workflow(&payload.workflow),
    });

    let path = dir.join(&filename);
    let bytes = serde_json::to_vec_pretty(&doc)
        .map_err(|e| AppError::Internal(format!("failed to serialize workflow: {e}")))?;
    if payload.overwrite {
        replace_workflow_file(&path, &bytes)
            .map_err(|e| AppError::Internal(format!("failed to write workflow file: {e}")))?;
    } else {
        write_new_workflow_file(&path, &bytes).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                AppError::Conflict {
                    code: ErrorCode::WorkflowExists,
                    message: format!("a saved workflow named {filename} already exists"),
                }
            } else {
                AppError::Internal(format!("failed to write workflow file: {e}"))
            }
        })?;
    }

    let has_interface = payload
        .workflow
        .get("interface")
        .and_then(|i| i.get("inputs"))
        .and_then(|arr| arr.as_array())
        .is_some_and(|a| !a.is_empty());

    Ok((
        StatusCode::CREATED,
        Json(WorkflowEntry {
            filename,
            name: trimmed,
            description: payload.description,
            workflow: payload.workflow,
            has_interface,
        }),
    ))
}

async fn delete_workflow(
    State(state): State<AppState>,
    Path(filename): Path<String>,
) -> Result<StatusCode, AppError> {
    sanitize_workflow_filename(&filename)?;

    if !filename.ends_with(".json") {
        return Err(AppError::BadRequest(
            "only .json workflow files can be deleted".into(),
        ));
    }

    let dir = state.resolve_workflows_dir().await;
    let path = dir.join(&filename);

    if !path.exists() {
        return Err(AppError::NotFound(format!(
            "workflow not found: {filename}"
        )));
    }

    std::fs::remove_file(&path)
        .map_err(|e| AppError::Internal(format!("failed to delete workflow: {e}")))?;

    Ok(StatusCode::NO_CONTENT)
}

async fn get_workflow_interface(
    State(state): State<AppState>,
    Path(filename): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    sanitize_workflow_filename(&filename)?;

    let workflows_dir = state.resolve_workflows_dir().await;
    let presets_dir = state.inner.config.read().await.paths.resolved_presets_dir();
    let path = match find_exact_entry(&workflows_dir, &filename).await {
        Some(path) => path,
        None => find_exact_entry(&presets_dir, &filename)
            .await
            .ok_or_else(|| AppError::NotFound(format!("workflow not found: {filename}")))?,
    };

    let contents = std::fs::read_to_string(&path)
        .map_err(|e| AppError::Internal(format!("failed to read workflow: {e}")))?;
    let parsed: serde_json::Value = serde_json::from_str(&contents)
        .map_err(|e| AppError::BadRequest(format!("invalid JSON: {e}")))?;

    let workflow = parsed.get("workflow").unwrap_or(&parsed);
    let interface = workflow
        .get("interface")
        .cloned()
        .unwrap_or(serde_json::json!({"inputs": [], "outputs": []}));

    Ok(Json(interface))
}

async fn list_fs(
    State(state): State<AppState>,
    axum::extract::Query(params): axum::extract::Query<FsListQuery>,
) -> Result<Json<Vec<FsEntry>>, AppError> {
    let workflows_resolved = state.resolve_workflows_dir().await;
    let config = state.inner.config.read().await;

    let base_name = params.base.as_deref().unwrap_or("models");
    let base_dir: PathBuf = match base_name {
        "models" => config.paths.resolved_models_dir(),
        "presets" => config.paths.resolved_presets_dir(),
        "workflows" => workflows_resolved,
        _ => {
            return Err(AppError::Forbidden(format!(
                "unknown base directory: {base_name}"
            )));
        }
    };

    if !base_dir.exists() {
        return Ok(Json(vec![]));
    }

    let canonical_base = base_dir.canonicalize().map_err(|e| {
        AppError::Internal(format!(
            "failed to canonicalize base dir {}: {e}",
            base_dir.display()
        ))
    })?;

    let (list_dir, name_filter) = if let Some(ref prefix) = params.prefix {
        let joined = canonical_base.join(prefix);
        if joined.is_dir() {
            (joined, None)
        } else {
            let parent = joined.parent().unwrap_or(&canonical_base).to_path_buf();
            let filter = joined.file_name().map(|n| n.to_string_lossy().to_string());
            (parent, filter)
        }
    } else {
        (canonical_base.clone(), None)
    };

    if !list_dir.exists() {
        return Ok(Json(vec![]));
    }

    let canonical_list = list_dir.canonicalize().map_err(|e| {
        AppError::Internal(format!(
            "failed to canonicalize list dir {}: {e}",
            list_dir.display()
        ))
    })?;

    // SECURITY: reject paths that escape the sandboxed base directory
    if !canonical_list.starts_with(&canonical_base) {
        return Err(AppError::Forbidden("path traversal detected".to_string()));
    }

    let read_dir = match std::fs::read_dir(&canonical_list) {
        Ok(rd) => rd,
        Err(_) => return Ok(Json(vec![])),
    };

    let mut entries: Vec<FsEntry> = Vec::new();
    for entry in read_dir.flatten() {
        let file_name = entry.file_name().to_string_lossy().to_string();

        if file_name.starts_with('.') {
            continue;
        }

        if let Some(ref filter) = name_filter {
            if !file_name.starts_with(filter.as_str()) {
                continue;
            }
        }

        // Follow symlinks so symlinked directories are reported as directories.
        let is_dir = entry.path().is_dir();

        let rel = canonical_list
            .join(&file_name)
            .strip_prefix(&canonical_base)
            .unwrap_or(StdPath::new(&file_name))
            .to_string_lossy()
            .to_string();

        let display_path = format!("{base_name}/{rel}");

        entries.push(FsEntry {
            name: file_name,
            is_dir,
            path: display_path,
        });
    }

    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });

    Ok(Json(entries))
}

/// Windows treats `/` literally after a `\\?\` prefix. Older UI versions
/// appended `/` to such paths, so switch them to `\` before browsing.
fn repair_verbatim_separators(raw: &str) -> std::borrow::Cow<'_, str> {
    if raw.starts_with(r"\\?\") {
        std::borrow::Cow::Owned(raw.replace('/', "\\"))
    } else {
        std::borrow::Cow::Borrowed(raw)
    }
}

async fn browse_fs(
    axum::extract::Query(params): axum::extract::Query<FsBrowseQuery>,
) -> Result<Json<Vec<FsEntry>>, AppError> {
    let raw_path = params
        .path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(".");

    let resolved_path = if let Some(suffix) = raw_path.strip_prefix('~') {
        #[cfg(unix)]
        let home = std::env::var("HOME").unwrap_or_default();
        #[cfg(windows)]
        let home = std::env::var("USERPROFILE").unwrap_or_default();
        format!("{home}{suffix}")
    } else {
        raw_path.to_string()
    };

    let browse_dir = PathBuf::from(repair_verbatim_separators(&resolved_path).as_ref());
    if !browse_dir.exists() || !browse_dir.is_dir() {
        return Ok(Json(vec![]));
    }

    // `dunce` drops the Windows `\\?\` prefix when the plain form is equivalent;
    // the UI appends `/` to returned paths, which Windows ignores after that prefix.
    let canonical_browse = dunce::canonicalize(&browse_dir).map_err(|e| {
        AppError::Internal(format!(
            "failed to canonicalize browse dir {}: {e}",
            browse_dir.display()
        ))
    })?;

    #[cfg(unix)]
    {
        if canonical_browse.starts_with(StdPath::new("/proc"))
            || canonical_browse.starts_with(StdPath::new("/sys"))
            || canonical_browse.starts_with(StdPath::new("/dev"))
        {
            return Err(AppError::Forbidden(
                "browsing this directory is not allowed".to_string(),
            ));
        }
    }

    let read_dir = match std::fs::read_dir(&canonical_browse) {
        Ok(rd) => rd,
        Err(_) => return Ok(Json(vec![])),
    };

    let prefix_lower = params
        .prefix
        .as_deref()
        .filter(|prefix| !prefix.is_empty())
        .map(str::to_lowercase);

    let mut entries: Vec<FsEntry> = Vec::new();
    for entry in read_dir.flatten() {
        let file_name = entry.file_name().to_string_lossy().to_string();

        if file_name.starts_with('.') {
            continue;
        }

        if let Some(ref prefix) = prefix_lower {
            if !file_name.to_lowercase().starts_with(prefix.as_str()) {
                continue;
            }
        }

        let canonical_entry = match dunce::canonicalize(entry.path()) {
            Ok(path) => path,
            Err(_) => continue,
        };

        // Check the resolved target so symlinked directories report as directories.
        let is_dir = canonical_entry.is_dir();

        entries.push(FsEntry {
            name: file_name,
            is_dir,
            path: canonical_entry.to_string_lossy().to_string(),
        });
    }

    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    entries.truncate(200);

    Ok(Json(entries))
}

async fn extract_frames(
    State(state): State<AppState>,
    Json(payload): Json<ExtractFramesRequest>,
) -> Result<(StatusCode, Json<ExtractFramesResponse>), AppError> {
    state.ensure_not_shutting_down()?;
    if payload.count == 0 || payload.count > 100 {
        return Err(AppError::BadRequest(
            "count must be between 1 and 100".to_string(),
        ));
    }

    let video_path = StdPath::new(&payload.video_path);
    if !video_path.exists() {
        return Err(AppError::BadRequest(format!(
            "video file not found: {}",
            payload.video_path
        )));
    }

    let cache = state.preview_cache()?;
    let _permit = cache.extractions.clone().try_acquire_owned().map_err(|_| {
        AppError::TooManyRequests("preview extraction is busy; retry shortly".into())
    })?;
    let session = cache.create()?;
    let preview_id = Uuid::new_v4().to_string();
    let mut probe = crate::runtime::command_for("ffprobe");
    probe.args(preview_probe_args(&payload.video_path));
    // The probe reads container metadata only and has its own short budget;
    // a probe that cannot finish in time falls back to the default estimate.
    let probe = match preview_cache::run_command(probe, &session, PREVIEW_PROBE_TIMEOUT).await {
        Ok(probe) => probe,
        Err(error) if preview_cache::is_timeout(&error) => {
            warn!(
                video_path = %payload.video_path,
                timeout_s = PREVIEW_PROBE_TIMEOUT.as_secs(),
                "preview probe timed out; sampling with the default frame estimate"
            );
            Vec::new()
        }
        Err(error) => return Err(error.into()),
    };
    let deadline = tokio::time::Instant::now() + preview_cache::EXTRACTION_TIMEOUT;

    let probe = parse_preview_probe(&probe);
    if let Some(duration) = probe.duration_seconds {
        // One input seek per sample: a single pass with `select` decodes every
        // frame up to the last sample, which on long 4K sources exceeds the
        // extraction budget.
        let times = preview_sample_times(duration, payload.count);
        extract_seeked_frames(&session, &payload.video_path, &probe, times, deadline).await?;
    } else {
        let interval = (probe.total_frames / payload.count as u64).max(1);
        let output_pattern = session.path().join("frame_%04d.png");
        let mut command = crate::runtime::command_for("ffmpeg");
        command
            .args(preview_extraction_args(
                &payload.video_path,
                probe.stream_index,
                interval,
                probe.color_matrix,
                payload.count,
            ))
            .arg(output_pattern);
        preview_cache::run_command(
            command,
            &session,
            deadline.saturating_duration_since(tokio::time::Instant::now()),
        )
        .await?;
    }

    let mut frames = Vec::new();
    for i in 1..=payload.count {
        let filename = format!("frame_{i:04}.png");
        let frame_path = session.path().join(&filename);
        if frame_path.exists() {
            frames.push(FrameInfo {
                index: i - 1,
                url: format!("/api/preview/frames/{preview_id}/{filename}"),
            });
        }
    }

    if frames.is_empty() {
        return Err(AppError::Internal("ffmpeg produced no frames".to_string()));
    }

    cache.insert(preview_id.clone(), session);

    info!(preview_id = %preview_id, frame_count = frames.len(), "Extracted preview frames");

    Ok((
        StatusCode::CREATED,
        Json(ExtractFramesResponse { preview_id, frames }),
    ))
}

/// ffprobe arguments for the preview's stream choice, frame count and source
/// matrix. Every video stream is listed with its disposition so the preview
/// can pick the stream a job decodes. The probe reads container metadata
/// only: `-count_frames` would decode the whole file, which alone can exceed
/// the extraction budget on long or 4K sources.
fn preview_probe_args(video_path: &str) -> Vec<String> {
    let video_path = crate::subprocess::positional_path(StdPath::new(video_path))
        .to_string_lossy()
        .into_owned();
    [
        "-v",
        "error",
        "-select_streams",
        "v",
        "-show_entries",
        "stream=index,nb_frames,duration,r_frame_rate,color_space:\
         stream_disposition=default,attached_pic:format=duration",
        "-of",
        "json",
        &video_path,
    ]
    .map(str::to_owned)
    .to_vec()
}

/// Frame count used when the preview probe gives nothing usable.
const PREVIEW_FALLBACK_FRAMES: u64 = 1000;

/// What the preview probe found: the stream to sample, roughly how many
/// frames it has, and the swscale input matrix.
#[derive(Debug, PartialEq)]
struct PreviewProbe {
    /// Absolute stream index; `None` when the probe gave nothing usable.
    stream_index: Option<usize>,
    total_frames: u64,
    color_matrix: &'static str,
    /// Stream (or container) duration; `None` when unknown.
    duration_seconds: Option<f64>,
}

impl PreviewProbe {
    fn fallback() -> Self {
        Self {
            stream_index: None,
            total_frames: PREVIEW_FALLBACK_FRAMES,
            color_matrix: crate::nodes::video_input::source_color_matrix(None),
            duration_seconds: None,
        }
    }

    #[cfg(test)]
    fn frames_and_matrix(&self) -> (u64, &'static str) {
        (self.total_frames, self.color_matrix)
    }
}

/// Stream choice, frame count and swscale input matrix from the preview
/// ffprobe JSON.
///
/// The stream is ranked like a job's (`primary_video_stream_rank`). The count
/// is its `nb_frames` when present, otherwise the stream (or container)
/// duration times `r_frame_rate`, otherwise 1000. It only spaces the sampled
/// frames, so an estimate is enough.
fn parse_preview_probe(probe: &[u8]) -> PreviewProbe {
    #[derive(Deserialize)]
    struct Probe {
        #[serde(default)]
        streams: Vec<ProbeStream>,
        format: Option<ProbeFormat>,
    }
    #[derive(Deserialize)]
    struct ProbeStream {
        index: Option<usize>,
        #[serde(default)]
        disposition: HashMap<String, serde_json::Value>,
        color_space: Option<String>,
        nb_frames: Option<String>,
        duration: Option<String>,
        r_frame_rate: Option<String>,
    }
    #[derive(Deserialize)]
    struct ProbeFormat {
        duration: Option<String>,
    }

    let Some(probe) = serde_json::from_slice::<Probe>(probe).ok() else {
        return PreviewProbe::fallback();
    };
    let format_duration = probe.format.and_then(|format| format.duration);
    let Some(stream) = probe.streams.into_iter().min_by_key(|stream| {
        let flag =
            |key| crate::nodes::video_input::disposition_value_set(stream.disposition.get(key));
        crate::nodes::video_input::primary_video_stream_rank(
            flag("attached_pic"),
            flag("default"),
            stream.index.unwrap_or(usize::MAX),
        )
    }) else {
        return PreviewProbe::fallback();
    };

    let positive = |value: f64| (value.is_finite() && value > 0.0).then_some(value);
    let counted = stream
        .nb_frames
        .as_deref()
        .and_then(|frames| frames.trim().parse::<u64>().ok())
        .filter(|&frames| frames > 0);
    let duration_seconds = [stream.duration.as_deref(), format_duration.as_deref()]
        .into_iter()
        .flatten()
        .find_map(|duration| duration.trim().parse::<f64>().ok().and_then(positive));
    let estimated = || {
        let duration = duration_seconds?;
        let rate = stream
            .r_frame_rate
            .as_deref()
            .and_then(crate::nodes::video_input::parse_frame_rate)
            .and_then(positive)?;
        Some((duration * rate).round() as u64).filter(|&frames| frames > 0)
    };
    let total_frames = counted
        .or_else(estimated)
        .unwrap_or(PREVIEW_FALLBACK_FRAMES);
    PreviewProbe {
        stream_index: stream.index,
        total_frames,
        color_matrix: crate::nodes::video_input::source_color_matrix(stream.color_space.as_deref()),
        duration_seconds,
    }
}

/// FFmpeg arguments (before the output pattern) that write `count` preview
/// frames sampled from the probed stream, or from the first video stream when
/// the probe chose none.
fn preview_extraction_args(
    video_path: &str,
    stream_index: Option<usize>,
    interval: u64,
    color_matrix: &str,
    count: u32,
) -> Vec<String> {
    let stream = stream_index.map_or_else(|| "0:v:0".to_owned(), |index| format!("0:{index}"));
    [
        "-nostdin",
        "-v",
        "error",
        "-i",
        video_path,
        "-map",
        &stream,
        "-vf",
        &preview_extraction_filter(interval, color_matrix),
        "-frames:v",
        &count.to_string(),
        "-vsync",
        PREVIEW_VSYNC_MODE,
    ]
    .map(str::to_owned)
    .to_vec()
}

/// Samples every `interval`-th frame and converts it to RGB with the source matrix,
/// matching how video jobs decode.
fn preview_extraction_filter(interval: u64, color_matrix: &str) -> String {
    format!(
        "select='not(mod(n\\,{interval}))',{}",
        preview_scale_filter(color_matrix)
    )
}

/// Converts to RGB with the source matrix, matching how video jobs decode.
fn preview_scale_filter(color_matrix: &str) -> String {
    format!(
        "scale=in_color_matrix={color_matrix}:flags={}",
        crate::nodes::video_input::RGB_DECODE_SCALE_FLAGS
    )
}

/// How many single-frame seeks run at once.
const PREVIEW_SEEK_CONCURRENCY: usize = 4;

/// Seconds of `count` evenly spaced samples: sample `k` sits at `k / count`
/// of the duration, the spacing frame selection gives.
fn preview_sample_times(duration_seconds: f64, count: u32) -> Vec<f64> {
    (0..count)
        .map(|k| duration_seconds * f64::from(k) / f64::from(count))
        .collect()
}

/// FFmpeg arguments (before the output file) that write the one frame at
/// `seconds`. The input seek jumps to the nearest earlier keyframe and decodes
/// only from there, so the cost does not grow with the sample's position.
fn preview_seek_args(
    video_path: &str,
    stream_index: Option<usize>,
    seconds: f64,
    color_matrix: &str,
) -> Vec<String> {
    let stream = stream_index.map_or_else(|| "0:v:0".to_owned(), |index| format!("0:{index}"));
    [
        "-nostdin",
        "-v",
        "error",
        "-ss",
        &format!("{seconds:.3}"),
        "-i",
        video_path,
        "-map",
        &stream,
        "-vf",
        &preview_scale_filter(color_matrix),
        "-frames:v",
        "1",
        "-update",
        "1",
    ]
    .map(str::to_owned)
    .to_vec()
}

/// Writes `frame_{k+1:04}.png` for each sample time with bounded concurrency.
/// A sample that fails is skipped; the error is returned only when no frame
/// was written at all.
async fn extract_seeked_frames(
    session: &preview_cache::PreviewSession,
    video_path: &str,
    probe: &PreviewProbe,
    times: Vec<f64>,
    deadline: tokio::time::Instant,
) -> anyhow::Result<()> {
    use futures_util::StreamExt as _;

    let results: Vec<anyhow::Result<()>> =
        futures_util::stream::iter(times.into_iter().enumerate())
            .map(|(k, seconds)| async move {
                let output = session.path().join(format!("frame_{:04}.png", k + 1));
                let mut command = crate::runtime::command_for("ffmpeg");
                command
                    .args(preview_seek_args(
                        video_path,
                        probe.stream_index,
                        seconds,
                        probe.color_matrix,
                    ))
                    .arg(&output);
                let result = preview_cache::run_command(
                    command,
                    session,
                    deadline.saturating_duration_since(tokio::time::Instant::now()),
                )
                .await;
                if result.is_err() {
                    // A killed or failed run may leave a partial image behind.
                    let _ = std::fs::remove_file(&output);
                }
                result.map(drop)
            })
            .buffer_unordered(PREVIEW_SEEK_CONCURRENCY)
            .collect()
            .await;
    let failures: Vec<_> = results.into_iter().filter_map(Result::err).collect();
    let written = std::fs::read_dir(session.path())
        .map(|mut entries| entries.any(|entry| entry.is_ok()))
        .unwrap_or(false);
    match failures.into_iter().next() {
        Some(error) if !written => Err(error),
        Some(error) => {
            warn!(video_path, error = %format!("{error:#}"), "some preview samples failed; returning the rest");
            Ok(())
        }
        None => Ok(()),
    }
}

async fn serve_preview_frame(
    State(state): State<AppState>,
    Path((preview_id, filename)): Path<(String, String)>,
) -> Result<Response, AppError> {
    if !preview_cache::valid_filename(&filename) {
        return Err(AppError::BadRequest("invalid preview filename".into()));
    }
    let session = state.preview_cache()?.get(&preview_id)?;
    let bytes = tokio::task::spawn_blocking(move || session.read(&filename))
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?
        .map_err(|_| AppError::NotFound("preview frame not found".into()))?;

    Ok((StatusCode::OK, [("content-type", "image/png")], bytes).into_response())
}

async fn delete_preview(
    State(state): State<AppState>,
    Path(preview_id): Path<String>,
) -> Result<StatusCode, AppError> {
    state.preview_cache()?.release(&preview_id);
    Ok(StatusCode::NO_CONTENT)
}

async fn process_frame(
    State(state): State<AppState>,
    Json(payload): Json<ProcessFrameRequest>,
) -> Result<Json<ProcessFrameResponse>, AppError> {
    let session = state.preview_cache()?.get(&payload.preview_id)?;

    let frame_number = payload
        .frame_index
        .checked_add(1)
        .ok_or_else(|| AppError::BadRequest("invalid preview frame index".to_owned()))?;
    let filename = format!("frame_{frame_number:04}.png");
    let frame_path = session.path().join(&filename);
    if !frame_path.exists() {
        return Err(AppError::NotFound(format!(
            "frame not found: index {}",
            payload.frame_index
        )));
    }

    let graph: PipelineGraph = serde_json::from_value(payload.workflow)
        .map_err(|error| AppError::BadRequest(format!("invalid preview workflow: {error}")))?;
    preview::validate(&graph, &state.inner.node_registry)
        .map_err(|error| AppError::BadRequest(format!("invalid preview workflow: {error:#}")))?;
    let filename = format!("processed-{}.png", Uuid::new_v4());
    let output = session.path().join(&filename);
    let result_slot = session.reserve_result()?;
    let (graph, trt_cache) = {
        let config = state.inner.config.read().await;
        let graph = resolve_workflow_model_paths(&graph, &config.paths)?;
        (graph, config.paths.resolved_trt_cache_dir())
    };
    state.ensure_not_shutting_down()?;
    // Jobs are ahead of a preview in the GPU's FIFO; report that instead of
    // waiting behind every one of them.
    let permit = match tokio::time::timeout(
        PREVIEW_GPU_WAIT,
        state.inner.gpu_semaphore.clone().acquire_owned(),
    )
    .await
    {
        Ok(permit) => permit.map_err(|error| AppError::Internal(error.to_string()))?,
        Err(_) => {
            let (running, queued, _) = state.active_job_counts();
            return Err(AppError::ServiceUnavailable(format!(
                "GPU is busy ({running} running, {queued} queued jobs); retry the preview when they finish"
            )));
        }
    };
    let inner = state.inner.clone();
    tokio::task::spawn_blocking(move || {
        // The blocking work owns admission even if the HTTP caller disconnects.
        let _permit = permit;
        let result = preview::process(graph, &inner.node_registry, &frame_path, &output, trt_cache)
            .and_then(|()| session.check_size());
        if result.is_err() {
            let _ = std::fs::remove_file(&output);
        } else {
            result_slot.forget();
        }
        session.touch();
        result
    })
    .await
    .map_err(|error| AppError::Internal(error.to_string()))?
    .map_err(|error| AppError::Internal(format!("preview processing failed: {error:#}")))?;
    let processed_url = format!("/api/preview/frames/{}/{}", payload.preview_id, filename);

    Ok(Json(ProcessFrameResponse { processed_url }))
}

#[derive(Deserialize)]
pub struct JellyfinProxyQuery {
    pub url: String,
    pub api_key: String,
    pub library_id: Option<String>,
}

async fn jellyfin_libraries(
    axum::extract::Query(params): axum::extract::Query<JellyfinProxyQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let client = JellyfinClient::new(&params.url, &params.api_key)
        .map_err(|e| AppError::BadRequest(e.to_string()))?;

    let libraries = client
        .get_libraries()
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    Ok(Json(serde_json::to_value(libraries).unwrap_or_default()))
}

async fn jellyfin_items(
    axum::extract::Query(params): axum::extract::Query<JellyfinProxyQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    let client = JellyfinClient::new(&params.url, &params.api_key)
        .map_err(|e| AppError::BadRequest(e.to_string()))?;

    let query = ItemQuery {
        parent_id: params.library_id,
        include_item_types: Some("Movie,Episode".to_string()),
        fields: Some("Path,Overview".to_string()),
        recursive: Some(true),
        ..Default::default()
    };

    let items = client
        .get_items(&query)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    Ok(Json(serde_json::to_value(items).unwrap_or_default()))
}

fn job_cancellation_watch(
    token: CancellationToken,
) -> (
    tokio::sync::watch::Receiver<bool>,
    tokio::task::JoinHandle<()>,
) {
    let (tx, rx) = tokio::sync::watch::channel(token.is_cancelled());
    let bridge = tokio::spawn(async move {
        tokio::select! {
            _ = token.cancelled() => {
                let _ = tx.send(true);
            }
            // Completion, failure, and unwinding all drop the executor's receiver.
            _ = tx.closed() => {}
        }
    });
    (rx, bridge)
}

/// Whether a job must hold the GPU permit: true unless every node is one of
/// [`GPU_FREE_NODE_TYPES`]. A graph whose order cannot be computed counts as
/// GPU-bound.
fn needs_gpu(workflow: &PipelineGraph) -> bool {
    workflow.execution_order().map_or(true, |order| {
        order
            .into_iter()
            .any(|index| !GPU_FREE_NODE_TYPES.contains(&workflow.node(index).node_type.as_str()))
    })
}

async fn run_job(state: AppState, job_id: String) {
    let permit = {
        let (cancel_token, needs_gpu) = {
            let job = match state.inner.jobs.get(&job_id) {
                Some(j) => j,
                None => return,
            };
            (job.cancel_token.clone(), needs_gpu(&job.workflow))
        };

        if cancel_token.is_cancelled() {
            finish_job(&state, &job_id, Err(WorkflowCancelled.into()));
            return;
        }

        tokio::select! {
            biased;
            _ = cancel_token.cancelled() => {
                finish_job(&state, &job_id, Err(WorkflowCancelled.into()));
                return;
            }
            permit = state.inner.gpu_semaphore.clone().acquire_owned(), if needs_gpu => {
                match permit {
                    Ok(p) => Some(p),
                    Err(_) => return,
                }
            }
            () = std::future::ready(()), if !needs_gpu => None,
        }
    };

    let running_snapshot = {
        let Some(mut job) = state.inner.jobs.get_mut(&job_id) else {
            return;
        };
        if job.cancel_token.is_cancelled() {
            None
        } else {
            job.status = JobStatus::Running;
            job.started_at = Some(Utc::now());
            Some(job.clone())
        }
    };

    let Some(snapshot) = running_snapshot else {
        drop(permit);
        finish_job(&state, &job_id, Err(WorkflowCancelled.into()));
        return;
    };

    if let Err(err) = state.persist_job_transition(&snapshot) {
        error!(job_id = %job_id, error = ?err, "Failed to persist running transition");
    }

    let result = {
        let (mut workflow, job_params, cancel_token) = {
            let Some(job) = state.inner.jobs.get(&job_id) else {
                return;
            };
            (
                job.workflow.clone(),
                job.params.clone(),
                job.cancel_token.clone(),
            )
        };
        let inner = Arc::clone(&state.inner);
        let paths = state.inner.config.read().await.paths.clone();
        let trt_cache_dir = paths.resolved_trt_cache_dir();

        // Clone the broadcast sender before entering the blocking closure
        // to avoid holding the DashMap read lock across the block_in_place boundary.
        let ws_tx = state.inner.progress_senders.get(&job_id).map(|r| r.clone());
        let batch_outputs = state
            .inner
            .batch_outputs
            .get(&job_id)
            .map(|claims| Arc::clone(claims.value()));

        let job_id_for_closure = job_id.clone();

        // All workflows use declared input types and the same cancellation path.
        // The streaming executor uses block_in_place internally as well.
        tokio::task::block_in_place(move || {
            // A panic anywhere below (param injection, compile, a scalar node, a
            // callback) must still end the job; otherwise it stays `running`.
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if let Some(params) = job_params.as_ref() {
                    workflow.inject_workflow_input_params(params);
                }
                let workflow = resolve_workflow_model_paths(&workflow, &paths)?;
                // Staged output names carry the job, and runtime output/staged
                // paths are recorded in `jobs.db` before or as they are created.
                let staged_output_hook = {
                    let inner_for_stage = Arc::clone(&inner);
                    let job_id_for_stage = job_id_for_closure.clone();
                    crate::node::StagedOutputHook::new(move |path: &StdPath| {
                        if let Ok(persistence) = &inner_for_stage.jobs_persistence {
                            persistence.record_staged_file(&job_id_for_stage, path)?;
                        }
                        Ok(())
                    })
                };
                let mut compile_ctx = VideoCompileContext::new(trt_cache_dir)
                    .with_staging_owner(job_id_for_closure.clone())
                    .with_staged_output_hook(staged_output_hook.clone());
                if let Some(claims) = batch_outputs {
                    compile_ctx = compile_ctx.with_batch_outputs(claims);
                }
                let fps_baseline = Mutex::new(None::<ProgressFpsBaseline>);
                let ws_tx_for_progress = ws_tx.clone();
                let ws_tx_for_debug = ws_tx.clone();

                let inner_for_cb = Arc::clone(&inner);
                let inner_for_debug = Arc::clone(&inner);
                let job_id_for_debug = job_id_for_closure.clone();
                let progress_cb: ProgressCallback =
                    Box::new(move |current_frame, total_frames, _hint| {
                        let now = Instant::now();
                        let fps = {
                            let mut baseline_guard = match fps_baseline.lock() {
                                Ok(guard) => guard,
                                Err(poisoned) => poisoned.into_inner(),
                            };
                            let (next_baseline, next_fps) = estimate_input_fps_from_second_frame(
                                *baseline_guard,
                                current_frame,
                                now,
                            );
                            *baseline_guard = next_baseline;
                            next_fps as f64
                        };
                        let eta = total_frames.and_then(|total| {
                            if fps > 0.0 && current_frame < total {
                                Some((total - current_frame) as f64 / fps)
                            } else {
                                None
                            }
                        });

                        let update = ProgressUpdate {
                            current_frame,
                            total_frames,
                            fps: fps as f32,
                            eta_seconds: eta,
                        };

                        if let Some(mut job) = inner_for_cb.jobs.get_mut(&job_id_for_closure) {
                            job.progress = Some(update.clone());
                        }

                        if let Some(tx) = &ws_tx_for_progress {
                            let _ = tx.send(JobWsEvent::from(update));
                        }
                    });

                let mut debug_throttle =
                    NodeDebugEventThrottle::new(Duration::from_millis(PRINT_PREVIEW_THROTTLE_MS));
                let mut node_debug_cb = move |event: NodeDebugValueEvent| {
                    // Recorded before throttling, so the replayed value is the latest.
                    inner_for_debug.record_debug_value(&job_id_for_debug, &event);
                    if !debug_throttle.should_emit(&event.node_id, Instant::now()) {
                        return;
                    }
                    if let Some(tx) = &ws_tx_for_debug {
                        let _ = tx.send(JobWsEvent::from(event));
                    }
                };

                let (cancel_watch_rx, _cancel_bridge) = job_cancellation_watch(cancel_token);
                let exec_ctx = crate::node::ExecutionContext {
                    cancellation: Some(cancel_watch_rx),
                    scratch: crate::node::ExecutionScratch::in_dir(
                        inner.data_dir.join(SCRATCH_DIR),
                    ),
                    staged_output_hook: Some(staged_output_hook),
                    ..Default::default()
                };

                SequentialExecutor::execute_with_execution_context_and_debug_hook(
                    &workflow,
                    &inner.node_registry,
                    Some(&compile_ctx),
                    Some(progress_cb),
                    exec_ctx,
                    Some(&mut node_debug_cb),
                )
            }))
            .unwrap_or_else(|payload| {
                Err(anyhow::anyhow!(
                    "job panicked: {}",
                    crate::logging::panic_payload_to_string(payload.as_ref())
                ))
            })
        })
    };

    // The executor has exited: free the GPU before the terminal state becomes
    // visible, so a client that sees it can rely on the slot being free.
    drop(permit);
    finish_job(&state, &job_id, result.map(drop));
}

fn apply_pending_terminal(job: &mut Job, transition: &PendingTerminalTransition) {
    job.status = transition.status;
    job.completed_at = Some(transition.completed_at);
    job.error = transition.error.clone();
    job.cancel_request = transition
        .cancel_reason
        .zip(transition.cancel_requested_at)
        .map(|(reason, requested_at)| CancelRequest {
            requested_at,
            reason,
        });
}

/// Records the terminal state of a job whose executor has exited (or never
/// started). A job that was asked to stop ends `cancelled` whether the
/// executor returned an error or ran to the end.
///
/// The terminal status is published to `state.inner.jobs` (and live progress
/// channels closed) only once `jobs.db` commits the update; if `jobs.db`
/// fails, the active status is held in memory while an atomic sidecar is
/// written to disk and background retries run until `jobs.db` recovers.
fn finish_job(state: &AppState, job_id: &str, result: Result<()>) {
    // The batch keeps this job's claims for as long as its other jobs run.
    state.inner.batch_outputs.remove(job_id);
    let prepared = {
        let Some(job) = state.inner.jobs.get(job_id) else {
            return;
        };
        let completed_at = Utc::now();
        // A cancel that arrives after the pipeline already succeeded came too
        // late to stop it: the output exists, so the job completed.
        let (status, error, cancel_request) = if job.cancel_token.is_cancelled() && result.is_err()
        {
            let request = job.cancel_request.unwrap_or(CancelRequest {
                requested_at: completed_at,
                reason: CancelReason::User,
            });
            if let Err(err) = &result {
                info!(job_id = %job_id, error = %format!("{err:#}"), "Cancelled job stopped with an error");
            }
            (
                JobStatus::Cancelled,
                Some(request.reason.message().to_owned()),
                Some(request),
            )
        } else {
            match &result {
                Ok(()) => (JobStatus::Completed, None, None),
                Err(err) => {
                    error!(job_id = %job_id, error = ?err, "Job execution failed");
                    (JobStatus::Failed, Some(format!("{err:#}")), None)
                }
            }
        };
        let transition = PendingTerminalTransition {
            job_id: job_id.to_owned(),
            status,
            completed_at,
            error,
            cancel_requested_at: cancel_request.map(|req| req.requested_at),
            cancel_reason: cancel_request.map(|req| req.reason),
        };
        let mut snapshot = job.clone();
        apply_pending_terminal(&mut snapshot, &transition);
        state.mark_terminal_committing(job_id);
        (transition, snapshot)
    };

    let (transition, snapshot) = prepared;
    match state.persist_job_transition(&snapshot) {
        Ok(()) => {
            if let Ok(store) = state.job_store() {
                store.remove_pending_terminal_sidecar(job_id);
            }
            #[cfg(test)]
            state.run_after_terminal_persist_hook(job_id);
            state.publish_terminal_transition(&transition);
            info!(job_id = %job_id, status = ?transition.status, "Job finished");
        }
        Err(err) => {
            error!(
                job_id = %job_id,
                status = ?transition.status,
                error = ?err,
                "Failed to persist terminal transition; holding active status until durable retry succeeds"
            );
            if let Ok(store) = state.job_store() {
                if let Err(sidecar_err) = store.write_pending_terminal_sidecar(&transition) {
                    error!(
                        job_id = %job_id,
                        error = ?sidecar_err,
                        "Failed to write pending terminal sidecar"
                    );
                }
            }
            state.retry_terminal_write(transition);
        }
    }
}

#[derive(Debug)]
pub enum AppError {
    BadRequest(String),
    Forbidden(String),
    NotFound(String),
    Internal(String),
    TooManyRequests(String),
    Conflict {
        code: ErrorCode,
        message: String,
    },
    PreconditionFailed {
        code: ErrorCode,
        message: String,
    },
    InvalidIdempotencyKey,
    IdempotencyConflict,
    ServiceUnavailable(String),
    /// Any status, with an optional machine-readable code.
    Rejected {
        status: StatusCode,
        code: Option<ErrorCode>,
        message: String,
    },
}

impl AppError {
    /// Attaches a machine-readable code, keeping the status and message.
    /// Variants that already carry a code keep it.
    fn with_code(self, code: ErrorCode) -> Self {
        let (status, message) = match self {
            AppError::BadRequest(message) => (StatusCode::BAD_REQUEST, message),
            AppError::Forbidden(message) => (StatusCode::FORBIDDEN, message),
            AppError::NotFound(message) => (StatusCode::NOT_FOUND, message),
            AppError::Internal(message) => (StatusCode::INTERNAL_SERVER_ERROR, message),
            AppError::TooManyRequests(message) => (StatusCode::TOO_MANY_REQUESTS, message),
            AppError::ServiceUnavailable(message) => (StatusCode::SERVICE_UNAVAILABLE, message),
            AppError::Rejected {
                status,
                code: None,
                message,
            } => (status, message),
            coded => return coded,
        };
        AppError::Rejected {
            status,
            code: Some(code),
            message,
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, message, code) = match self {
            AppError::BadRequest(msg) => (StatusCode::BAD_REQUEST, msg, None),
            AppError::Forbidden(msg) => (StatusCode::FORBIDDEN, msg, None),
            AppError::NotFound(msg) => (StatusCode::NOT_FOUND, msg, None),
            AppError::TooManyRequests(msg) => (StatusCode::TOO_MANY_REQUESTS, msg, None),
            AppError::Internal(msg) => (StatusCode::INTERNAL_SERVER_ERROR, msg, None),
            AppError::Conflict { code, message } => (StatusCode::CONFLICT, message, Some(code)),
            AppError::PreconditionFailed { code, message } => {
                (StatusCode::PRECONDITION_FAILED, message, Some(code))
            }
            AppError::InvalidIdempotencyKey => (
                StatusCode::BAD_REQUEST,
                "invalid idempotency key".to_string(),
                Some(ErrorCode::InvalidIdempotencyKey),
            ),
            AppError::IdempotencyConflict => (
                StatusCode::CONFLICT,
                "idempotency key conflicts with an existing submission".to_string(),
                Some(ErrorCode::IdempotencyConflict),
            ),
            AppError::ServiceUnavailable(msg) => (StatusCode::SERVICE_UNAVAILABLE, msg, None),
            AppError::Rejected {
                status,
                code,
                message,
            } => (status, message, code),
        };

        let body = Json(ErrorResponse {
            error: message,
            code,
        });
        (status, body).into_response()
    }
}

impl From<anyhow::Error> for AppError {
    fn from(err: anyhow::Error) -> Self {
        AppError::Internal(format!("{:#}", err))
    }
}

fn job_to_response(job: &Job) -> JobResponse {
    JobResponse {
        id: job.id.clone(),
        status: job.status.into(),
        created_at: job.created_at,
        started_at: job.started_at,
        completed_at: job.completed_at,
        progress: job.progress.clone(),
        error: job.error.clone(),
        workflow_name: job.workflow_name.clone(),
        workflow_source: job.workflow_source.clone(),
        params: job
            .params
            .as_ref()
            .map(|params| params.clone().into_iter().collect()),
        rerun_of_job_id: job.rerun_of_job_id.clone(),
        duration_ms: job_duration_ms(job),
        cancel_requested: job.cancel_request.is_some(),
        cancel_requested_at: job.cancel_request.map(|request| request.requested_at),
        cancel_reason: job.cancel_request.map(|request| request.reason.into()),
    }
}

fn workflow_name_from_request(workflow: &serde_json::Value, fallback: &str) -> String {
    workflow
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(fallback)
        .to_string()
}

fn extract_workflow_input_params(
    workflow: &serde_json::Value,
) -> Option<HashMap<String, serde_json::Value>> {
    let nodes = workflow.get("nodes")?.as_array()?;
    let workflow_input = nodes
        .iter()
        .find(|node| node.get("node_type").and_then(|t| t.as_str()) == Some("WorkflowInput"))?;
    let params = workflow_input.get("params")?.as_object()?;

    let mut extracted = HashMap::new();
    for (key, value) in params {
        if matches!(
            key.as_str(),
            "ports" | "interface_inputs" | "interface_outputs"
        ) {
            continue;
        }

        extracted.insert(key.clone(), value.clone());
    }

    if extracted.is_empty() {
        None
    } else {
        Some(extracted)
    }
}

fn job_duration_ms(job: &Job) -> Option<i64> {
    let completed_at = job.completed_at?;
    let started_at = job.started_at.unwrap_or(job.created_at);
    Some((completed_at - started_at).num_milliseconds().max(0))
}

pub fn default_app_state() -> AppState {
    let dd = crate::config::data_dir(None);
    let cfg_path = crate::config::config_path(&dd);
    let config = match AppConfig::load_from_path(&cfg_path) {
        Ok(config) => config,
        Err(err) => {
            warn!(error = %err, "Failed to load config file, using defaults");
            AppConfig::default()
        }
    };
    app_state_with_config(config, cfg_path, dd)
}

pub fn app_state_with_config(
    config: AppConfig,
    config_path: PathBuf,
    data_dir: PathBuf,
) -> AppState {
    let mut node_registry = NodeRegistry::new();
    register_all_nodes(&mut node_registry);
    let model_registry = ModelRegistry::with_builtin_models(config.paths.resolved_models_dir());
    let presets = load_builtin_presets(&config.paths.resolved_presets_dir());
    AppState::new(
        node_registry,
        model_registry,
        presets,
        config,
        config_path,
        data_dir,
    )
}

#[cfg(test)]
mod tests {
    mod iroh_tests;
    use super::*;
    use crate::debug_event::NodeDebugValueEvent;
    use crate::types::PortType;
    use axum::body::Body;
    use axum::http::Request;
    use rusqlite::Connection;
    use tower::{Service, ServiceExt};

    /// Field names of `value`'s JSON object, sorted.
    fn json_keys(value: impl Serialize) -> Vec<String> {
        let mut keys: Vec<String> = serde_json::to_value(value)
            .unwrap()
            .as_object()
            .expect("response serializes as an object")
            .keys()
            .cloned()
            .collect();
        keys.sort();
        keys
    }

    /// The cancel fields appear only on jobs something asked to stop, so a job
    /// that was never cancelled keeps its v0.1.10 field set (pinned in
    /// `crates/protocol/tests/v0_1_10_compat.rs`).
    #[test]
    fn job_response_reports_a_cancel_request_only_when_there_is_one() {
        let mut job = build_test_job("cancel-fields".into(), JobStatus::Running, None);
        assert!(!json_keys(job_to_response(&job)).contains(&"cancel_requested".to_owned()));

        job.request_cancel(CancelReason::User);
        let response = serde_json::to_value(job_to_response(&job)).unwrap();
        assert_eq!(response["status"], "running");
        assert_eq!(response["cancel_requested"], true);
        assert_eq!(response["cancel_reason"], "user");
        assert!(response["cancel_requested_at"].is_string());
        assert!(job.cancel_token.is_cancelled());
    }

    #[test]
    fn preview_extraction_uses_variable_frame_rate_sync_mode() {
        assert_eq!(PREVIEW_VSYNC_MODE, "vfr");
    }

    #[test]
    fn preview_probe_reports_frame_count_and_source_matrix() {
        // The container's frame count wins.
        let counted = br#"{"streams":[{"nb_frames":"240","duration":"99.0","r_frame_rate":"24/1","color_space":"smpte170m"}],"format":{"duration":"99.0"}}"#;
        assert_eq!(
            parse_preview_probe(counted).frames_and_matrix(),
            (240, "smpte170m")
        );

        let untagged = br#"{"streams":[{"color_space":"unknown","nb_frames":"12"}]}"#;
        assert_eq!(
            parse_preview_probe(untagged).frames_and_matrix(),
            (12, "bt709")
        );
    }

    #[test]
    fn preview_probe_estimates_frames_from_duration_and_rate() {
        // Matroska has no stream frame count: stream duration x frame rate.
        let stream_duration = br#"{"streams":[{"duration":"10.010000","r_frame_rate":"24000/1001","color_space":"bt709"}],"format":{"duration":"12.0"}}"#;
        assert_eq!(
            parse_preview_probe(stream_duration).frames_and_matrix(),
            (240, "bt709")
        );

        // Without a stream duration the container duration is used.
        let format_duration = br#"{"streams":[{"nb_frames":"N/A","r_frame_rate":"25/1"}],"format":{"duration":"1440.000000"}}"#;
        assert_eq!(
            parse_preview_probe(format_duration).frames_and_matrix(),
            (36_000, "bt709")
        );
    }

    #[test]
    fn preview_probe_reports_the_duration_to_seek_in() {
        // The stream duration wins over the container's.
        let both = br#"{"streams":[{"duration":"10.5","r_frame_rate":"24/1"}],"format":{"duration":"12.0"}}"#;
        assert_eq!(parse_preview_probe(both).duration_seconds, Some(10.5));
        let container = br#"{"streams":[{"nb_frames":"240"}],"format":{"duration":"1440.000000"}}"#;
        assert_eq!(
            parse_preview_probe(container).duration_seconds,
            Some(1440.0)
        );
        // Without a usable duration there is nothing to seek in.
        for probe in [
            &br#"{"streams":[{"nb_frames":"240","duration":"N/A"}],"format":{}}"#[..],
            br#"{"streams":[{"duration":"0"}]}"#,
            br#"garbage"#,
        ] {
            assert_eq!(
                parse_preview_probe(probe).duration_seconds,
                None,
                "{}",
                String::from_utf8_lossy(probe)
            );
        }
    }

    #[test]
    fn preview_samples_are_spaced_like_frame_selection() {
        // Sample k sits at k/count of the duration, as frame k*total/count does.
        assert_eq!(preview_sample_times(100.0, 4), [0.0, 25.0, 50.0, 75.0]);
        assert_eq!(preview_sample_times(7.5, 1), [0.0]);
    }

    #[test]
    fn preview_seek_reads_one_frame_after_an_input_seek() {
        let args = preview_seek_args("/media/input.mkv", Some(2), 1234.5678, "bt709");
        // `-ss` before `-i` seeks the demuxer instead of decoding up to the
        // sample, which is what keeps long 4K sources inside the budget.
        let seek = args.iter().position(|arg| arg == "-ss").unwrap();
        let input = args.iter().position(|arg| arg == "-i").unwrap();
        assert!(seek < input, "{args:?}");
        assert_eq!(args[seek + 1], "1234.568");
        assert_eq!(args[input + 1], "/media/input.mkv");
        let map = args.iter().position(|arg| arg == "-map").unwrap();
        assert!(map > input, "-map must be an output option: {args:?}");
        assert_eq!(args[map + 1], "0:2");
        // The same RGB conversion as the sampled path, without frame selection.
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "-vf" && pair[1] == preview_scale_filter("bt709")));
        assert!(args.windows(2).any(|pair| pair == ["-frames:v", "1"]));
        assert!(args.windows(2).any(|pair| pair == ["-update", "1"]));

        let args = preview_seek_args("/media/input.mkv", None, 0.0, "bt709");
        let map = args.iter().position(|arg| arg == "-map").unwrap();
        assert_eq!(args[map + 1], "0:v:0");
    }

    #[test]
    fn preview_probe_falls_back_to_1000_frames() {
        for probe in [
            &br#"garbage"#[..],
            br#""#,
            br#"{"streams":[]}"#,
            // A rate without any duration, and a duration without a usable rate.
            br#"{"streams":[{"r_frame_rate":"24/1"}],"format":{}}"#,
            br#"{"streams":[{"r_frame_rate":"0/0"}],"format":{"duration":"60.0"}}"#,
            br#"{"streams":[{"nb_frames":"0","r_frame_rate":"24/1","duration":"N/A"}]}"#,
        ] {
            assert_eq!(
                parse_preview_probe(probe).frames_and_matrix(),
                (1000, "bt709"),
                "{}",
                String::from_utf8_lossy(probe)
            );
        }
    }

    #[test]
    fn preview_probe_picks_the_video_stream_jobs_decode() {
        // Cover art is skipped and the default stream wins over a lower index,
        // like `select_primary_video_stream`; frames and matrix come from it.
        let probe = br#"{"streams":[
            {"index":0,"nb_frames":"1","color_space":"bt470bg","disposition":{"default":1,"attached_pic":1}},
            {"index":1,"nb_frames":"100","color_space":"smpte170m","disposition":{"default":0,"attached_pic":0}},
            {"index":3,"nb_frames":"240","color_space":"bt709","disposition":{"default":1,"attached_pic":0}}
        ]}"#;
        let parsed = parse_preview_probe(probe);
        assert_eq!(parsed.stream_index, Some(3));
        assert_eq!(parsed.frames_and_matrix(), (240, "bt709"));

        // Without dispositions the lowest index wins.
        let plain = br#"{"streams":[{"index":2,"nb_frames":"5"},{"index":1,"nb_frames":"7"}]}"#;
        let parsed = parse_preview_probe(plain);
        assert_eq!(parsed.stream_index, Some(1));
        assert_eq!(parsed.frames_and_matrix(), (7, "bt709"));

        // An unusable probe chooses no stream.
        assert_eq!(parse_preview_probe(b"garbage").stream_index, None);
    }

    #[test]
    fn preview_probe_reads_container_metadata_without_decoding() {
        let args = preview_probe_args("/media/input.mkv");
        assert!(!args.iter().any(|arg| arg == "-count_frames"), "{args:?}");
        assert!(
            args.windows(2).any(|pair| pair
                == [
                    "-show_entries",
                    "stream=index,nb_frames,duration,r_frame_rate,color_space:\
                     stream_disposition=default,attached_pic:format=duration"
                ]),
            "{args:?}"
        );
        // Every video stream is listed so the preview can pick the one jobs decode.
        assert!(args.windows(2).any(|pair| pair == ["-select_streams", "v"]));
        assert_eq!(args.last().map(String::as_str), Some("/media/input.mkv"));
        assert!(PREVIEW_PROBE_TIMEOUT < preview_cache::EXTRACTION_TIMEOUT);
    }

    #[test]
    fn preview_probe_keeps_an_option_like_relative_path_a_path() {
        let args = preview_probe_args("-clip.mkv");
        let anchored = StdPath::new(".").join("-clip.mkv");
        assert_eq!(args.last().map(String::as_str), anchored.to_str());
    }

    #[test]
    fn preview_extraction_samples_the_probed_video_stream() {
        let args = preview_extraction_args("/media/input.mkv", Some(2), 25, "bt709", 4);
        let input = args.iter().position(|arg| arg == "-i").unwrap();
        assert_eq!(args[input + 1], "/media/input.mkv");
        // Without `-map` FFmpeg would pick the "best" (largest) video stream
        // instead of the one the probe chose.
        let map = args.iter().position(|arg| arg == "-map").unwrap();
        assert!(map > input, "-map must be an output option: {args:?}");
        assert_eq!(args[map + 1], "0:2");

        // A probe that chose nothing (failed or timed out) samples the first
        // video stream.
        let args = preview_extraction_args("/media/input.mkv", None, 25, "bt709", 4);
        let map = args.iter().position(|arg| arg == "-map").unwrap();
        assert_eq!(args[map + 1], "0:v:0");
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "-vf" && pair[1] == preview_extraction_filter(25, "bt709")));
        assert!(args.windows(2).any(|pair| pair == ["-frames:v", "4"]));
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "-vsync" && pair[1] == PREVIEW_VSYNC_MODE));
    }

    #[tokio::test]
    #[ignore = "requires ffmpeg with libx264"]
    async fn preview_extraction_reads_frames_from_the_stream_jobs_decode() {
        // Given: a clip whose second video stream is the default one, so jobs
        // decode it, while `v:0` is a smaller non-default stream.
        let state = test_state();
        let video_path = state.inner.data_dir.join("two-video-streams.mkv");
        let status = crate::runtime::command_for("ffmpeg")
            .args(["-v", "error", "-y"])
            .args(["-f", "lavfi", "-i", "testsrc2=size=160x90:rate=24"])
            .args(["-f", "lavfi", "-i", "testsrc2=size=320x180:rate=24"])
            .args(["-map", "0:v", "-map", "1:v", "-t", "2", "-c:v", "libx264"])
            .args(["-disposition:v:0", "0", "-disposition:v:1", "default"])
            .arg(&video_path)
            .status()
            .unwrap();
        assert!(status.success(), "failed to write the fixture");

        // When: preview frames are extracted.
        let Json(response) = extract_frames(
            State(state.clone()),
            Json(ExtractFramesRequest {
                video_path: video_path.to_string_lossy().into_owned(),
                count: 3,
            }),
        )
        .await
        .map(|(_, json)| json)
        .map_err(|error| error.into_response().status())
        .unwrap();

        // Then: every frame comes from the default stream, as in a job.
        assert_eq!(response.frames.len(), 3);
        let session = state
            .preview_cache()
            .unwrap()
            .get(&response.preview_id)
            .unwrap();
        for frame in &response.frames {
            let filename = frame.url.rsplit('/').next().unwrap();
            let png = session.read(filename).unwrap();
            let width = u32::from_be_bytes(png[16..20].try_into().unwrap());
            let height = u32::from_be_bytes(png[20..24].try_into().unwrap());
            assert_eq!((width, height), (320, 180), "{filename}");
        }
    }

    #[tokio::test]
    #[ignore = "requires ffmpeg with libx264"]
    async fn preview_extraction_seeks_to_evenly_spaced_samples() {
        // Given: a clip that is red for 4 s and then blue for 4 s, with one
        // keyframe every 2 s.
        let state = test_state();
        let video_path = state.inner.data_dir.join("red-then-blue.mkv");
        let status = crate::runtime::command_for("ffmpeg")
            .args(["-v", "error", "-y"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "color=red:size=64x36:rate=24:duration=4",
            ])
            .args([
                "-f",
                "lavfi",
                "-i",
                "color=blue:size=64x36:rate=24:duration=4",
            ])
            .args([
                "-filter_complex",
                "[0:v][1:v]concat=n=2:v=1[v]",
                "-map",
                "[v]",
            ])
            .args(["-c:v", "libx264", "-g", "48", "-pix_fmt", "yuv420p"])
            .arg(&video_path)
            .status()
            .unwrap();
        assert!(status.success(), "failed to write the fixture");

        // When: four preview frames are extracted.
        let Json(response) = extract_frames(
            State(state.clone()),
            Json(ExtractFramesRequest {
                video_path: video_path.to_string_lossy().into_owned(),
                count: 4,
            }),
        )
        .await
        .map(|(_, json)| json)
        .map_err(|error| error.into_response().status())
        .unwrap();

        // Then: samples at 0, 2, 4 and 6 s are red, red, blue, blue, and keep
        // the index-to-file mapping frame processing relies on.
        assert_eq!(
            response
                .frames
                .iter()
                .map(|frame| frame.index)
                .collect::<Vec<_>>(),
            [0, 1, 2, 3]
        );
        let session = state
            .preview_cache()
            .unwrap()
            .get(&response.preview_id)
            .unwrap();
        let mut colors = Vec::new();
        for frame in &response.frames {
            let filename = frame.url.rsplit('/').next().unwrap();
            assert_eq!(filename, format!("frame_{:04}.png", frame.index + 1));
            let output = crate::runtime::command_for("ffmpeg")
                .args(["-v", "error", "-i"])
                .arg(session.path().join(filename))
                .args([
                    "-vf",
                    "scale=1:1",
                    "-f",
                    "rawvideo",
                    "-pix_fmt",
                    "rgb24",
                    "-",
                ])
                .output()
                .unwrap();
            assert!(output.status.success(), "failed to read {filename}");
            let [red, _, blue] = output.stdout[..3] else {
                unreachable!()
            };
            colors.push(if red > blue { "red" } else { "blue" });
        }
        assert_eq!(colors, ["red", "red", "blue", "blue"]);
    }

    #[test]
    fn preview_extraction_converts_with_the_source_matrix() {
        assert_eq!(
            preview_extraction_filter(25, "bt709"),
            "select='not(mod(n\\,25))',scale=in_color_matrix=bt709:flags=bicubic+accurate_rnd+full_chroma_int"
        );
    }

    fn test_state() -> AppState {
        test_state_with_data_dir(test_data_dir())
    }

    fn test_state_with_data_dir(data_dir: PathBuf) -> AppState {
        let mut node_registry = NodeRegistry::new();
        node_registry.register("test_source", |_params| {
            Ok(Box::new(TestNode {
                node_type: "test_source".to_string(),
                inputs: vec![],
                outputs: vec![crate::node::PortDefinition {
                    name: "output".to_string(),
                    port_type: PortType::VideoFrames,
                    required: true,
                    default_value: None,
                }],
            }))
        });
        node_registry.register("test_sink", |_params| {
            Ok(Box::new(TestNode {
                node_type: "test_sink".to_string(),
                inputs: vec![crate::node::PortDefinition {
                    name: "input".to_string(),
                    port_type: PortType::VideoFrames,
                    required: true,
                    default_value: None,
                }],
                outputs: vec![],
            }))
        });
        node_registry.register("test_delay", |params| {
            let sleep_ms = params
                .get("sleep_ms")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            Ok(Box::new(DelayNode { sleep_ms }))
        });
        node_registry.register("test_panic", |_params| Ok(Box::new(PanicNode)));
        node_registry.register("test_hold", |params| {
            let name = params
                .get("gate")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            Ok(Box::new(HoldNode {
                gate: TestGate::named(name),
            }))
        });

        let model_registry = ModelRegistry::with_builtin_models(test_models_dir());
        AppState::new(
            node_registry,
            model_registry,
            DashMap::new(),
            AppConfig::default(),
            test_config_path(),
            data_dir,
        )
    }

    fn next_test_temp_id() -> u64 {
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    fn test_config_path() -> PathBuf {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "videnoa-core-server-test-{}-{timestamp}-{}.toml",
            std::process::id(),
            next_test_temp_id()
        ))
    }

    fn test_models_dir() -> PathBuf {
        std::env::temp_dir().join("models")
    }

    #[tokio::test]
    async fn job_cancellation_bridge_exits_when_execution_drops_its_receiver() {
        let token = CancellationToken::new();
        let (rx, bridge) = job_cancellation_watch(token.clone());
        drop(rx);
        tokio::time::timeout(Duration::from_secs(1), bridge)
            .await
            .expect("completed or failed jobs must not retain a cancellation bridge")
            .expect("bridge must not panic");
        assert!(!token.is_cancelled());
    }

    #[tokio::test]
    async fn job_cancellation_bridge_starts_cancelled_before_it_is_scheduled() {
        let token = CancellationToken::new();
        token.cancel();
        let (rx, bridge) = job_cancellation_watch(token);
        assert!(*rx.borrow());
        bridge.await.expect("bridge must not panic");
    }

    #[tokio::test]
    async fn job_cancellation_bridge_forwards_cancellation() {
        let token = CancellationToken::new();
        let (mut rx, bridge) = job_cancellation_watch(token.clone());
        token.cancel();
        tokio::time::timeout(Duration::from_secs(1), rx.changed())
            .await
            .expect("cancellation must reach the executor")
            .expect("bridge must publish cancellation before closing");
        assert!(*rx.borrow());
        bridge.await.expect("bridge must not panic");
    }

    fn test_data_dir() -> PathBuf {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "videnoa-test-data-{}-{timestamp}-{}",
            std::process::id(),
            next_test_temp_id()
        ))
    }

    fn temp_path(path: &str) -> PathBuf {
        std::env::temp_dir().join(path)
    }

    fn temp_path_str(path: &str) -> String {
        temp_path(path).to_string_lossy().to_string()
    }

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "{prefix}-{}-{timestamp}-{}",
            std::process::id(),
            next_test_temp_id()
        ))
    }

    fn write_json_file(path: &StdPath, value: &serde_json::Value) {
        let bytes = serde_json::to_vec_pretty(value).expect("serialize test workflow JSON");
        std::fs::write(path, bytes).expect("write test workflow JSON");
    }

    async fn set_workflow_lookup_dirs(
        state: &AppState,
        workflows_dir: PathBuf,
        presets_dir: PathBuf,
    ) {
        let mut config = state.inner.config.write().await;
        config.paths.workflows_dir = workflows_dir;
        config.paths.presets_dir = presets_dir;
    }

    fn test_router() -> Router {
        app_router(test_state())
    }

    fn valid_workflow_json() -> serde_json::Value {
        serde_json::json!({
            "nodes": [
                {"id": "src", "node_type": "test_source", "params": {}},
                {"id": "dst", "node_type": "test_sink", "params": {}}
            ],
            "connections": [
                {
                    "from_node": "src",
                    "from_port": "output",
                    "to_node": "dst",
                    "to_port": "input",
                    "port_type": "VideoFrames"
                }
            ]
        })
    }

    /// A gate a test opens to let a [`HoldNode`] finish. Unlike a timed
    /// delay, it keeps an executor running for exactly as long as the test
    /// needs, however slow the machine is.
    struct TestGate {
        open: Mutex<bool>,
        opened: std::sync::Condvar,
        /// Set once a [`HoldNode`] is inside `execute`. A persisted `running`
        /// row comes earlier: the executor still checks for cancellation
        /// before it starts the node, so a cancel in between ends the job
        /// without ever holding it.
        held: std::sync::atomic::AtomicBool,
    }

    impl TestGate {
        fn named(name: &str) -> Arc<Self> {
            static GATES: OnceLock<Mutex<HashMap<String, Arc<TestGate>>>> = OnceLock::new();
            GATES
                .get_or_init(Default::default)
                .lock()
                .unwrap()
                .entry(name.to_owned())
                .or_insert_with(|| {
                    Arc::new(TestGate {
                        open: Mutex::new(false),
                        opened: std::sync::Condvar::new(),
                        held: std::sync::atomic::AtomicBool::new(false),
                    })
                })
                .clone()
        }

        fn open(&self) {
            *self.open.lock().unwrap() = true;
            self.opened.notify_all();
        }

        /// Waits until a [`HoldNode`] on this gate is running.
        async fn wait_until_held(&self) {
            let deadline = Instant::now() + WAIT_BUDGET;
            while !self.held.load(std::sync::atomic::Ordering::SeqCst) {
                assert!(Instant::now() < deadline, "no job reached the test gate");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }

    /// Runs until its gate opens, ignoring cancellation, like a first
    /// TensorRT engine build.
    struct HoldNode {
        gate: Arc<TestGate>,
    }

    impl crate::node::Node for HoldNode {
        fn node_type(&self) -> &str {
            "test_hold"
        }

        fn accepts_config_param(&self, key: &str) -> bool {
            key == "gate"
        }

        fn input_ports(&self) -> Vec<crate::node::PortDefinition> {
            vec![]
        }

        fn output_ports(&self) -> Vec<crate::node::PortDefinition> {
            vec![]
        }

        fn execute(
            &mut self,
            _inputs: &std::collections::HashMap<String, crate::types::PortData>,
            _ctx: &crate::node::ExecutionContext,
        ) -> Result<std::collections::HashMap<String, crate::types::PortData>> {
            self.gate
                .held
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let open = self.gate.open.lock().unwrap();
            let (open, _) = self
                .gate
                .opened
                .wait_timeout_while(open, Duration::from_secs(120), |open| !*open)
                .unwrap();
            anyhow::ensure!(*open, "test gate was never opened");
            Ok(std::collections::HashMap::new())
        }
    }

    /// A workflow whose only node runs until the named gate opens.
    fn gate_workflow_json(gate: &str) -> serde_json::Value {
        serde_json::json!({
            "nodes": [{"id": "hold", "node_type": "test_hold", "params": {"gate": gate}}],
            "connections": []
        })
    }

    fn delay_workflow_json(sleep_ms: u64) -> serde_json::Value {
        serde_json::json!({
            "nodes": [
                {
                    "id": "delay",
                    "node_type": "test_delay",
                    "params": {
                        "sleep_ms": sleep_ms
                    }
                }
            ],
            "connections": []
        })
    }

    fn workflow_input_output_json() -> serde_json::Value {
        serde_json::json!({
            "nodes": [
                {"id": "wi", "node_type": "WorkflowInput", "params": {
                    "ports": [{"name": "greeting", "port_type": "Str"}]
                }},
                {"id": "wo", "node_type": "WorkflowOutput", "params": {
                    "ports": [{"name": "greeting", "port_type": "Str"}]
                }}
            ],
            "connections": [
                {
                    "from_node": "wi",
                    "from_port": "greeting",
                    "to_node": "wo",
                    "to_port": "greeting",
                    "port_type": "Str"
                }
            ],
            "interface": {
                "inputs": [{"name": "greeting", "port_type": "Str"}],
                "outputs": [{"name": "greeting", "port_type": "Str"}]
            }
        })
    }

    fn persisted_job_status(data_dir: &StdPath, job_id: &str) -> Option<String> {
        let db_path = data_dir.join("jobs.db");
        let conn = Connection::open(db_path).ok()?;
        conn.query_row(
            "SELECT status FROM jobs WHERE id = ?1",
            rusqlite::params![job_id],
            |row| row.get(0),
        )
        .ok()
    }

    fn build_test_job(
        id: String,
        status: JobStatus,
        params: Option<HashMap<String, serde_json::Value>>,
    ) -> Job {
        let workflow: PipelineGraph =
            serde_json::from_value(valid_workflow_json()).expect("workflow should deserialize");
        let created_at = Utc::now() - chrono::Duration::seconds(5);
        let started_at = if status == JobStatus::Queued {
            None
        } else {
            Some(created_at + chrono::Duration::seconds(1))
        };
        let completed_at = if matches!(
            status,
            JobStatus::Completed | JobStatus::Failed | JobStatus::Cancelled
        ) {
            Some(created_at + chrono::Duration::seconds(2))
        } else {
            None
        };
        let error = match status {
            JobStatus::Failed => Some("source failed".to_string()),
            JobStatus::Cancelled => Some("source cancelled".to_string()),
            _ => None,
        };

        Job {
            id,
            status,
            workflow,
            created_at,
            started_at,
            completed_at,
            progress: None,
            error,
            cancel_token: CancellationToken::new(),
            params,
            workflow_name: "Source Workflow".to_string(),
            workflow_source: WORKFLOW_SOURCE_API_JOBS.to_string(),
            rerun_of_job_id: None,
            cancel_request: None,
        }
    }

    fn insert_test_job(state: &AppState, job: Job) {
        state
            .persist_job_snapshot(&job)
            .expect("persist source job snapshot");
        state.inner.jobs.insert(job.id.clone(), job);
    }

    #[test]
    fn a_cancel_that_arrives_after_the_job_succeeded_reports_completed() {
        let state = test_state();
        let job = build_test_job("late-cancel".to_owned(), JobStatus::Running, None);
        job.cancel_token.cancel();
        insert_test_job(&state, job);

        finish_job(&state, "late-cancel", Ok(()));

        let job = state.inner.jobs.get("late-cancel").expect("job is kept");
        assert_eq!(job.status, JobStatus::Completed);
        assert!(job.error.is_none(), "{:?}", job.error);
        assert!(job.cancel_request.is_none());
    }

    #[test]
    fn a_job_cancelled_before_it_ran_reports_cancelled() {
        let state = test_state();
        let job = build_test_job("early-cancel".to_owned(), JobStatus::Queued, None);
        job.cancel_token.cancel();
        insert_test_job(&state, job);

        finish_job(&state, "early-cancel", Err(WorkflowCancelled.into()));

        let job = state.inner.jobs.get("early-cancel").expect("job is kept");
        assert_eq!(job.status, JobStatus::Cancelled);
    }

    struct TestNode {
        node_type: String,
        inputs: Vec<crate::node::PortDefinition>,
        outputs: Vec<crate::node::PortDefinition>,
    }

    struct DelayNode {
        sleep_ms: u64,
    }

    impl crate::node::Node for TestNode {
        fn node_type(&self) -> &str {
            &self.node_type
        }
        fn input_ports(&self) -> Vec<crate::node::PortDefinition> {
            self.inputs.clone()
        }
        fn output_ports(&self) -> Vec<crate::node::PortDefinition> {
            self.outputs.clone()
        }
        fn execute(
            &mut self,
            _inputs: &std::collections::HashMap<String, crate::types::PortData>,
            _ctx: &crate::node::ExecutionContext,
        ) -> Result<std::collections::HashMap<String, crate::types::PortData>> {
            Ok(std::collections::HashMap::new())
        }
    }

    /// Panics when executed, standing in for a bug in a node or in session setup.
    struct PanicNode;

    impl crate::node::Node for PanicNode {
        fn node_type(&self) -> &str {
            "test_panic"
        }

        fn input_ports(&self) -> Vec<crate::node::PortDefinition> {
            vec![]
        }

        fn output_ports(&self) -> Vec<crate::node::PortDefinition> {
            vec![]
        }

        fn execute(
            &mut self,
            _inputs: &std::collections::HashMap<String, crate::types::PortData>,
            _ctx: &crate::node::ExecutionContext,
        ) -> Result<std::collections::HashMap<String, crate::types::PortData>> {
            panic!("injected node panic");
        }
    }

    /// Fails when run unless its `model_path` param names an existing file.
    struct ModelPathNode {
        model_path: PathBuf,
    }

    impl crate::node::Node for ModelPathNode {
        fn node_type(&self) -> &str {
            "test_model"
        }

        fn accepts_config_param(&self, key: &str) -> bool {
            key == "model_path"
        }

        fn input_ports(&self) -> Vec<crate::node::PortDefinition> {
            vec![]
        }

        fn output_ports(&self) -> Vec<crate::node::PortDefinition> {
            vec![]
        }

        fn execute(
            &mut self,
            _inputs: &std::collections::HashMap<String, crate::types::PortData>,
            _ctx: &crate::node::ExecutionContext,
        ) -> Result<std::collections::HashMap<String, crate::types::PortData>> {
            anyhow::ensure!(
                self.model_path.is_file(),
                "model not found: {}",
                self.model_path.display()
            );
            Ok(std::collections::HashMap::new())
        }
    }

    impl crate::node::Node for DelayNode {
        fn node_type(&self) -> &str {
            "test_delay"
        }

        fn accepts_config_param(&self, key: &str) -> bool {
            key == "sleep_ms"
        }

        fn input_ports(&self) -> Vec<crate::node::PortDefinition> {
            vec![]
        }

        fn output_ports(&self) -> Vec<crate::node::PortDefinition> {
            vec![]
        }

        fn execute(
            &mut self,
            _inputs: &std::collections::HashMap<String, crate::types::PortData>,
            _ctx: &crate::node::ExecutionContext,
        ) -> Result<std::collections::HashMap<String, crate::types::PortData>> {
            if self.sleep_ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(self.sleep_ms));
            }
            Ok(std::collections::HashMap::new())
        }
    }

    async fn send_request(router: &mut Router, request: Request<Body>) -> axum::response::Response {
        router
            .as_service()
            .ready()
            .await
            .unwrap()
            .call(request)
            .await
            .unwrap()
    }

    /// Upper bound of the waits below. They return as soon as the condition
    /// holds; the bound only has to outlast the job store's fsyncs, which
    /// take seconds when the whole suite (and other builds) share one disk.
    const WAIT_BUDGET: Duration = Duration::from_secs(30);

    async fn wait_for_job_terminal_status(state: &AppState, job_id: &str) -> JobStatus {
        const POLL_INTERVAL_MS: u64 = 50;
        const MAX_POLLS: usize = (WAIT_BUDGET.as_millis() / POLL_INTERVAL_MS as u128) as usize;

        for _ in 0..MAX_POLLS {
            if let Some(job) = state.inner.jobs.get(job_id) {
                if matches!(
                    job.status,
                    JobStatus::Completed | JobStatus::Failed | JobStatus::Cancelled
                ) {
                    return job.status;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(POLL_INTERVAL_MS)).await;
        }

        panic!("job {job_id} did not reach terminal status within timeout");
    }

    async fn wait_for_persisted_status(data_dir: &StdPath, job_id: &str, expected: &str) -> bool {
        const POLL_INTERVAL_MS: u64 = 25;
        const MAX_POLLS: usize = (WAIT_BUDGET.as_millis() / POLL_INTERVAL_MS as u128) as usize;

        for _ in 0..MAX_POLLS {
            if persisted_job_status(data_dir, job_id).as_deref() == Some(expected) {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(POLL_INTERVAL_MS)).await;
        }

        false
    }

    #[tokio::test]
    async fn test_about_endpoint_reports_build_identity() {
        let mut app = test_router();
        let req = Request::builder()
            .uri("/api/about")
            .body(Body::empty())
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["name"], "Videnoa");
        assert_eq!(json["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(json["source_url"], "https://github.com/ControlNet/videnoa");
    }

    #[tokio::test]
    async fn test_health_endpoint() {
        let mut app = test_router();
        let req = Request::builder()
            .uri("/api/health")
            .body(Body::empty())
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["status"], "ok");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn health_reports_gpu_capacity_and_job_counts() {
        // Given: one job holding the GPU, one queued behind it and one queued
        // job that was cancelled while its executor is still stopping.
        let state = test_state();
        let mut app = app_router(state.clone());
        let gate = state
            .inner
            .gpu_semaphore
            .clone()
            .acquire_owned()
            .await
            .unwrap();
        let mut running = build_test_job("health-running".into(), JobStatus::Running, None);
        running.request_cancel(CancelReason::User);
        insert_test_job(&state, running);
        insert_test_job(
            &state,
            build_test_job("health-queued".into(), JobStatus::Queued, None),
        );
        insert_test_job(
            &state,
            build_test_job("health-done".into(), JobStatus::Completed, None),
        );

        let req = Request::builder()
            .uri("/api/health")
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        // Then: `status` is unchanged and the capacity fields are additive.
        assert_eq!(json["status"], "ok");
        assert_eq!(json["gpu_slots"], 1);
        assert_eq!(json["running"], 1);
        assert_eq!(json["queued"], 1);
        assert_eq!(json["cancelling"], 1);
        drop(gate);
    }

    #[tokio::test]
    async fn health_reports_the_protocol_version() {
        let mut app = test_router();
        let req = Request::builder()
            .uri("/api/health")
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();

        // A Controller reads it with the shared wire type.
        let health: videnoa_protocol::HealthResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(health.status, videnoa_protocol::HealthStatus::Ok);
        assert_eq!(health.protocol(), videnoa_protocol::PROTOCOL_VERSION);
        assert_eq!(health.gpu_slots, Some(GPU_SLOTS));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn job_submissions_beyond_the_queue_bound_are_refused_with_503() {
        // Given: the GPU is busy and the queue is full.
        let state = test_state();
        let mut app = app_router(state.clone());
        let _gate = state
            .inner
            .gpu_semaphore
            .clone()
            .acquire_owned()
            .await
            .unwrap();
        for _ in 0..MAX_ACTIVE_JOBS {
            create_job_id(&mut app, delay_workflow_json(0)).await;
        }

        // When/then: one more job, a batch and a rerun are all refused with
        // 503, which the Controller treats as transient.
        let (status, json) = post_json(
            &mut app,
            "/api/jobs",
            serde_json::json!({ "workflow": delay_workflow_json(0) }),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{json}");
        assert!(
            json["error"]
                .as_str()
                .unwrap_or_default()
                .contains("queue is full"),
            "{json}"
        );
        assert_eq!(json["code"], "queue_full", "{json}");
        let (status, _) = post_json(
            &mut app,
            "/api/batch",
            serde_json::json!({ "file_paths": ["/media/a.mkv"], "workflow": delay_workflow_json(0) }),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let failed = build_test_job("queue-full-rerun".into(), JobStatus::Failed, None);
        insert_test_job(&state, failed);
        let (status, _) = post_json(
            &mut app,
            "/api/jobs/queue-full-rerun/rerun",
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            state
                .inner
                .jobs
                .iter()
                .filter(|job| !job.status.is_terminal())
                .count(),
            MAX_ACTIVE_JOBS
        );
    }

    /// The capacity check and the insert are one step, so submissions that
    /// arrive together cannot all pass the check for the last free slot.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_submissions_do_not_overfill_the_queue() {
        let state = test_state();
        let mut app = app_router(state.clone());
        let _gate = state
            .inner
            .gpu_semaphore
            .clone()
            .acquire_owned()
            .await
            .unwrap();
        for _ in 0..MAX_ACTIVE_JOBS - 1 {
            create_job_id(&mut app, delay_workflow_json(0)).await;
        }

        let submissions: Vec<_> = (0..16)
            .map(|_| {
                let app = app.clone();
                tokio::spawn(async move {
                    let request = Request::builder()
                        .method("POST")
                        .uri("/api/jobs")
                        .header("content-type", "application/json")
                        .body(Body::from(
                            serde_json::json!({ "workflow": delay_workflow_json(0) }).to_string(),
                        ))
                        .unwrap();
                    app.oneshot(request).await.unwrap().status()
                })
            })
            .collect();
        let mut created = 0;
        for submission in submissions {
            if submission.await.unwrap() == StatusCode::CREATED {
                created += 1;
            }
        }

        assert_eq!(created, 1);
        assert_eq!(
            state
                .inner
                .jobs
                .iter()
                .filter(|job| !job.status.is_terminal())
                .count(),
            MAX_ACTIVE_JOBS
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scalar_only_jobs_do_not_wait_for_the_gpu() {
        // Given: the GPU is busy.
        let state = all_nodes_state();
        let mut app = app_router(state.clone());
        let _gate = state
            .inner
            .gpu_semaphore
            .clone()
            .acquire_owned()
            .await
            .unwrap();

        // When: a workflow without any frame-processing node is submitted.
        let (status, json) = post_json(
            &mut app,
            "/api/jobs",
            serde_json::json!({
                "workflow": workflow_input_output_json(),
                "params": {"greeting": "hello"}
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{json}");
        let job_id = json["id"].as_str().unwrap().to_owned();

        // Then: it runs to completion without the GPU permit.
        assert_eq!(
            wait_for_job_terminal_status(&state, &job_id).await,
            JobStatus::Completed
        );
    }

    #[test]
    fn only_graphs_made_of_known_scalar_nodes_skip_the_gpu() {
        let graph = |types: &[&str]| -> PipelineGraph {
            let nodes: Vec<_> = types
                .iter()
                .enumerate()
                .map(|(index, node_type)| {
                    serde_json::json!({"id": format!("n{index}"), "node_type": node_type, "params": {}})
                })
                .collect();
            serde_json::from_value(serde_json::json!({"nodes": nodes, "connections": []})).unwrap()
        };
        assert!(!needs_gpu(&graph(&[
            "WorkflowInput",
            "Downloader",
            "HttpRequest",
            "PathJoiner",
            "Print",
            "WorkflowOutput"
        ])));
        // Frame pipelines, nested workflows and node types this list does not
        // know (new nodes, test nodes) keep the GPU permit.
        assert!(needs_gpu(&graph(&[
            "WorkflowInput",
            "VideoInput",
            "VideoOutput"
        ])));
        assert!(needs_gpu(&graph(&["Workflow"])));
        assert!(needs_gpu(&graph(&["test_delay"])));
    }

    #[tokio::test]
    async fn preview_processing_gives_up_quickly_while_the_gpu_is_busy() {
        // Given: a preview session with one extracted frame, and a job holding
        // the GPU.
        let state = all_nodes_state();
        let cache = state.preview_cache().unwrap();
        let session = cache.create().unwrap();
        std::fs::write(session.path().join("frame_0001.png"), b"never decoded").unwrap();
        cache.insert("busy-gpu".into(), session);
        let _busy = state
            .inner
            .gpu_semaphore
            .clone()
            .acquire_owned()
            .await
            .unwrap();
        let workflow = serde_json::json!({
            "nodes": [
                {"id": "in", "node_type": "VideoInput", "params": {}},
                {"id": "out", "node_type": "VideoOutput", "params": {}}
            ],
            "connections": [frames_edge("in", "out")]
        });

        // When: a frame is processed.
        let started = Instant::now();
        let response = tokio::time::timeout(
            Duration::from_secs(30),
            process_frame(
                State(state.clone()),
                Json(ProcessFrameRequest {
                    preview_id: "busy-gpu".into(),
                    frame_index: 0,
                    workflow,
                }),
            ),
        )
        .await
        .expect("preview must not wait for the GPU indefinitely")
        .err()
        .expect("preview must not run while the GPU is busy")
        .into_response();

        // Then: it is refused promptly with a retryable status and a reason.
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(
            json["error"]
                .as_str()
                .unwrap_or_default()
                .contains("GPU is busy"),
            "{json}"
        );
    }

    #[tokio::test]
    async fn test_get_config_endpoint() {
        let mut app = test_router();
        let req = Request::builder()
            .uri("/api/config")
            .body(Body::empty())
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let config: AppConfig = serde_json::from_slice(&body).unwrap();

        assert_eq!(config.paths.models_dir, PathBuf::from("models"));
        assert_eq!(config.server.port, 3000);
    }

    #[tokio::test]
    async fn test_put_config_endpoint() {
        let state = test_state();
        let config_path = state.inner.config_path.clone();
        let mut app = app_router(state);

        let updated = AppConfig {
            iroh: crate::config::IrohConfig::default(),
            auth: crate::config::AuthConfig::default(),
            paths: crate::config::PathsConfig {
                models_dir: PathBuf::from("models_custom"),
                trt_cache_dir: PathBuf::from("cache_custom"),
                presets_dir: PathBuf::from("presets_custom"),
                workflows_dir: PathBuf::from("workflows_custom"),
            },
            server: crate::config::ServerConfig {
                port: 4321,
                host: "127.0.0.1".to_string(),
                allowed_hosts: vec!["nas.local".to_string()],
            },
            locale: "zh-CN".to_string(),
            performance: crate::config::PerformanceConfig {
                profiling_enabled: true,
            },
        };

        let req = Request::builder()
            .method("PUT")
            .uri("/api/config")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&updated).unwrap()))
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let returned: AppConfig = serde_json::from_slice(&body).unwrap();
        assert_eq!(returned, updated);

        let req = Request::builder()
            .uri("/api/config")
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let reloaded: AppConfig = serde_json::from_slice(&body).unwrap();
        assert_eq!(reloaded, updated);

        assert!(config_path.exists());
        let _ = std::fs::remove_file(config_path);
    }

    #[tokio::test]
    async fn test_create_job_valid() {
        let mut app = test_router();
        let body = serde_json::json!({
            "workflow": valid_workflow_json()
        });

        let req = Request::builder()
            .method("POST")
            .uri("/api/jobs")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::CREATED);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(json["id"].is_string());
        assert_eq!(json["status"], "queued");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_create_job_video_pipeline() {
        let mut node_registry = NodeRegistry::new();
        register_all_nodes(&mut node_registry);
        let model_registry = ModelRegistry::with_builtin_models(test_models_dir());
        let state = AppState::new(
            node_registry,
            model_registry,
            DashMap::new(),
            AppConfig::default(),
            test_config_path(),
            test_data_dir(),
        );
        let mut app = app_router(state.clone());

        let workflow = serde_json::json!({
            "nodes": [
                {"id": "input", "node_type": "VideoInput", "params": {
                    "path": temp_path_str("nonexistent-video-videnoa-test.mkv")
                }},
                {"id": "output", "node_type": "VideoOutput", "params": {
                    "output_path": temp_path_str("nonexistent-video-videnoa-test.out.mkv")
                }}
            ],
            "connections": [
                {
                    "from_node": "input",
                    "from_port": "source_path",
                    "to_node": "output",
                    "to_port": "source_path",
                    "port_type": "Path"
                },
                {
                    "from_node": "input",
                    "from_port": "frames",
                    "to_node": "output",
                    "to_port": "frames",
                    "port_type": "VideoFrames"
                }
            ]
        });
        let body = serde_json::json!({ "workflow": workflow });

        let req = Request::builder()
            .method("POST")
            .uri("/api/jobs")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::CREATED);

        let resp_body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let create_json: serde_json::Value = serde_json::from_slice(&resp_body).unwrap();
        let job_id = create_json["id"].as_str().unwrap().to_string();

        let status = wait_for_job_terminal_status(&state, &job_id).await;
        let job = state.inner.jobs.get(&job_id).unwrap();
        assert_eq!(status, JobStatus::Failed);
        let err_msg = job.error.as_deref().unwrap_or("");
        assert!(
            !err_msg.contains("CompileContext"),
            "should not fail due to missing CompileContext, got: {err_msg}"
        );
    }

    fn all_nodes_state() -> AppState {
        let mut node_registry = NodeRegistry::new();
        register_all_nodes(&mut node_registry);
        let model_registry = ModelRegistry::with_builtin_models(test_models_dir());
        AppState::new(
            node_registry,
            model_registry,
            DashMap::new(),
            AppConfig::default(),
            test_config_path(),
            test_data_dir(),
        )
    }

    /// POST a workflow to /api/jobs and return the status plus the response body.
    async fn post_job(state: &AppState, workflow: serde_json::Value) -> (StatusCode, String) {
        let mut app = app_router(state.clone());
        let body = serde_json::json!({ "workflow": workflow });
        let req = Request::builder()
            .method("POST")
            .uri("/api/jobs")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = send_request(&mut app, req).await;
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).to_string())
    }

    fn frames_edge(from: &str, to: &str) -> serde_json::Value {
        serde_json::json!({"from_node": from, "from_port": "frames", "to_node": to,
                           "to_port": "frames", "port_type": "VideoFrames"})
    }

    fn source_path_edge(from: &str, to: &str) -> serde_json::Value {
        serde_json::json!({"from_node": from, "from_port": "source_path", "to_node": to,
                           "to_port": "source_path", "port_type": "Path"})
    }

    #[tokio::test]
    async fn test_create_job_rejects_video_output_without_output_path() {
        let state = all_nodes_state();
        let workflow = serde_json::json!({
            "nodes": [
                {"id": "input", "node_type": "VideoInput", "params": {"path": temp_path_str("in.mkv")}},
                {"id": "output", "node_type": "VideoOutput", "params": {}}
            ],
            "connections": [frames_edge("input", "output"), source_path_edge("input", "output")]
        });

        let (status, body) = post_job(&state, workflow).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body.contains("node 'output' missing required input port 'output_path'"),
            "{body}"
        );
        assert!(state.inner.jobs.is_empty(), "no job may be queued");
    }

    #[tokio::test]
    async fn test_create_job_rejects_non_source_feeding_video_frames() {
        let state = all_nodes_state();
        let workflow = serde_json::json!({
            "nodes": [
                {"id": "const", "node_type": "Constant", "params": {"type": "Path", "value": temp_path_str("in.mkv")}},
                {"id": "output", "node_type": "VideoOutput", "params": {"output_path": temp_path_str("out.mkv")}}
            ],
            "connections": [
                frames_edge("const", "output"),
                {"from_node": "const", "from_port": "value", "to_node": "output",
                 "to_port": "source_path", "port_type": "Path"}
            ]
        });

        let (status, body) = post_job(&state, workflow).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body.contains("node 'const' of type 'Constant' cannot be the VideoFrames source"),
            "{body}"
        );
        assert!(state.inner.jobs.is_empty(), "no job may be queued");
    }

    #[tokio::test]
    async fn test_create_job_rejects_frame_chain_fan_out() {
        let state = all_nodes_state();
        let workflow = serde_json::json!({
            "nodes": [
                {"id": "input", "node_type": "VideoInput", "params": {"path": temp_path_str("in.mkv")}},
                {"id": "out_a", "node_type": "VideoOutput", "params": {"output_path": temp_path_str("a.mkv")}},
                {"id": "out_b", "node_type": "VideoOutput", "params": {"output_path": temp_path_str("b.mkv")}}
            ],
            "connections": [
                frames_edge("input", "out_a"), frames_edge("input", "out_b"),
                source_path_edge("input", "out_a"), source_path_edge("input", "out_b")
            ]
        });

        let (status, body) = post_job(&state, workflow).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("fan-out detected"), "{body}");
        assert!(state.inner.jobs.is_empty(), "no job may be queued");
    }

    #[tokio::test]
    async fn test_create_job_rejects_multiple_video_sources() {
        let state = all_nodes_state();
        let workflow = serde_json::json!({
            "nodes": [
                {"id": "in_a", "node_type": "VideoInput", "params": {"path": temp_path_str("a.mkv")}},
                {"id": "in_b", "node_type": "VideoInput", "params": {"path": temp_path_str("b.mkv")}},
                {"id": "out_a", "node_type": "VideoOutput", "params": {"output_path": temp_path_str("a.out.mkv")}},
                {"id": "out_b", "node_type": "VideoOutput", "params": {"output_path": temp_path_str("b.out.mkv")}}
            ],
            "connections": [
                frames_edge("in_a", "out_a"), frames_edge("in_b", "out_b"),
                source_path_edge("in_a", "out_a"), source_path_edge("in_b", "out_b")
            ]
        });

        let (status, body) = post_job(&state, workflow).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("multiple source nodes detected"), "{body}");
        assert!(state.inner.jobs.is_empty(), "no job may be queued");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_create_job_with_params() {
        let mut node_registry = NodeRegistry::new();
        register_all_nodes(&mut node_registry);
        let model_registry = ModelRegistry::with_builtin_models(test_models_dir());
        let state = AppState::new(
            node_registry,
            model_registry,
            DashMap::new(),
            AppConfig::default(),
            test_config_path(),
            test_data_dir(),
        );
        let mut app = app_router(state.clone());

        let workflow = workflow_input_output_json();
        let body = serde_json::json!({
            "workflow": workflow,
            "params": {"greeting": "hello world"}
        });

        let req = Request::builder()
            .method("POST")
            .uri("/api/jobs")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::CREATED);

        let resp_body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let create_json: serde_json::Value = serde_json::from_slice(&resp_body).unwrap();
        let job_id = create_json["id"].as_str().unwrap().to_string();

        let status = wait_for_job_terminal_status(&state, &job_id).await;

        let job = state.inner.jobs.get(&job_id).unwrap();
        assert_eq!(
            status,
            JobStatus::Completed,
            "expected Completed, got {:?}, error: {:?}",
            job.status,
            job.error
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_create_job_infers_workflow_input_params_when_top_level_params_missing() {
        let mut node_registry = NodeRegistry::new();
        register_all_nodes(&mut node_registry);
        let model_registry = ModelRegistry::with_builtin_models(test_models_dir());
        let state = AppState::new(
            node_registry,
            model_registry,
            DashMap::new(),
            AppConfig::default(),
            test_config_path(),
            test_data_dir(),
        );
        let mut app = app_router(state.clone());

        let body = serde_json::json!({
            "workflow": {
                "nodes": [
                    {"id": "wi", "node_type": "WorkflowInput", "params": {
                        "ports": [{"name": "greeting", "port_type": "Str"}],
                        "greeting": "hello from interface"
                    }},
                    {"id": "wo", "node_type": "WorkflowOutput", "params": {
                        "ports": [{"name": "greeting", "port_type": "Str"}]
                    }}
                ],
                "connections": [
                    {
                        "from_node": "wi",
                        "from_port": "greeting",
                        "to_node": "wo",
                        "to_port": "greeting",
                        "port_type": "Str"
                    }
                ],
                "interface": {
                    "inputs": [{"name": "greeting", "port_type": "Str"}],
                    "outputs": [{"name": "greeting", "port_type": "Str"}]
                }
            }
        });

        let req = Request::builder()
            .method("POST")
            .uri("/api/jobs")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::CREATED);

        let resp_body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let create_json: serde_json::Value = serde_json::from_slice(&resp_body).unwrap();
        let job_id = create_json["id"].as_str().unwrap().to_string();

        let job = state
            .inner
            .jobs
            .get(&job_id)
            .expect("job should remain available");

        let params = job
            .params
            .as_ref()
            .expect("params should be inferred from WorkflowInput node params");
        assert_eq!(
            params.get("greeting"),
            Some(&serde_json::json!("hello from interface"))
        );
    }

    #[tokio::test]
    async fn test_create_job_prefers_explicit_workflow_name_over_workflow_payload_name() {
        let state = test_state();
        let mut app = app_router(state.clone());

        let body = serde_json::json!({
            "workflow_name": "Named from request",
            "workflow": {
                "name": "Name inside workflow JSON",
                "nodes": [
                    {"id": "src", "node_type": "test_source", "params": {}},
                    {"id": "dst", "node_type": "test_sink", "params": {}}
                ],
                "connections": [
                    {
                        "from_node": "src",
                        "from_port": "output",
                        "to_node": "dst",
                        "to_port": "input",
                        "port_type": "VideoFrames"
                    }
                ]
            }
        });

        let req = Request::builder()
            .method("POST")
            .uri("/api/jobs")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::CREATED);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let job_id = json["id"]
            .as_str()
            .expect("job id should be present")
            .to_string();

        let job = state
            .inner
            .jobs
            .get(&job_id)
            .expect("job should exist in memory");
        assert_eq!(job.workflow_name, "Named from request");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_create_job_jellyfin_video_manual_node_params_execute_successfully() {
        let mut node_registry = NodeRegistry::new();
        register_all_nodes(&mut node_registry);
        let model_registry = ModelRegistry::with_builtin_models(test_models_dir());
        let state = AppState::new(
            node_registry,
            model_registry,
            DashMap::new(),
            AppConfig::default(),
            test_config_path(),
            test_data_dir(),
        );
        let mut app = app_router(state.clone());

        let workflow = serde_json::json!({
            "nodes": [
                {"id": "jelly", "node_type": "JellyfinVideo", "params": {
                    "jellyfin_url": "http://localhost:8096",
                    "api_key": "test-api-key",
                    "item_id": "episode-01"
                }},
                {"id": "wo", "node_type": "WorkflowOutput", "params": {
                    "ports": [{"name": "video_url", "port_type": "Str"}]
                }}
            ],
            "connections": [
                {
                    "from_node": "jelly",
                    "from_port": "video_url",
                    "to_node": "wo",
                    "to_port": "video_url",
                    "port_type": "Str"
                }
            ],
            "interface": {
                "inputs": [],
                "outputs": [{"name": "video_url", "port_type": "Str"}]
            }
        });

        let body = serde_json::json!({ "workflow": workflow });
        let req = Request::builder()
            .method("POST")
            .uri("/api/jobs")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::CREATED);

        let resp_body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let create_json: serde_json::Value = serde_json::from_slice(&resp_body).unwrap();
        let job_id = create_json["id"]
            .as_str()
            .expect("job id should be present")
            .to_string();

        let status = wait_for_job_terminal_status(&state, &job_id).await;
        let job = state
            .inner
            .jobs
            .get(&job_id)
            .expect("job should remain queryable in state");

        assert_eq!(
            status,
            JobStatus::Completed,
            "expected Completed, got {:?}, error: {:?}",
            job.status,
            job.error
        );
        assert!(
            job.error.is_none(),
            "manual node params path should not fail JellyfinVideo Str input resolution"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_create_job_constant_str_param_validates_and_executes_across_boundary() {
        let mut node_registry = NodeRegistry::new();
        register_all_nodes(&mut node_registry);
        let model_registry = ModelRegistry::with_builtin_models(test_models_dir());
        let state = AppState::new(
            node_registry,
            model_registry,
            DashMap::new(),
            AppConfig::default(),
            test_config_path(),
            test_data_dir(),
        );
        let mut app = app_router(state.clone());

        let workflow = serde_json::json!({
            "nodes": [
                {"id": "constant", "node_type": "Constant", "params": {
                    "type": "Str",
                    "value": "hello-from-constant"
                }},
                {"id": "wo", "node_type": "WorkflowOutput", "params": {
                    "ports": [{"name": "value", "port_type": "Str"}]
                }}
            ],
            "connections": [
                {
                    "from_node": "constant",
                    "from_port": "value",
                    "to_node": "wo",
                    "to_port": "value",
                    "port_type": "Str"
                }
            ],
            "interface": {
                "inputs": [],
                "outputs": [{"name": "value", "port_type": "Str"}]
            }
        });

        let body = serde_json::json!({ "workflow": workflow });
        let req = Request::builder()
            .method("POST")
            .uri("/api/jobs")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::CREATED);

        let resp_body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let create_json: serde_json::Value = serde_json::from_slice(&resp_body).unwrap();
        let job_id = create_json["id"]
            .as_str()
            .expect("job id should be present")
            .to_string();

        let status = wait_for_job_terminal_status(&state, &job_id).await;
        let job = state
            .inner
            .jobs
            .get(&job_id)
            .expect("job should remain queryable in state");

        assert_eq!(
            status,
            JobStatus::Completed,
            "expected Completed, got {:?}, error: {:?}",
            job.status,
            job.error
        );
        assert!(
            job.error.is_none(),
            "Constant type=Str should validate and execute without Int/Str boundary mismatch"
        );
    }

    #[tokio::test]
    async fn test_create_job_invalid_workflow() {
        let mut app = test_router();
        let body = serde_json::json!({
            "workflow": {"invalid": true}
        });

        let req = Request::builder()
            .method("POST")
            .uri("/api/jobs")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn workflow_names_match_only_with_the_same_case() {
        let names = || ["Anime.json", "other.json"].map(std::ffi::OsString::from);
        assert!(has_exact_name(names(), "Anime.json"));
        assert!(!has_exact_name(names(), "anime.json"));
        assert!(!has_exact_name(names(), "ANIME.JSON"));
        assert!(!has_exact_name(names(), "missing.json"));
    }

    #[tokio::test]
    async fn a_differently_cased_saved_workflow_does_not_shadow_a_preset() {
        let state = test_state();
        let workflows_dir = unique_temp_dir("videnoa-case-workflows");
        let presets_dir = unique_temp_dir("videnoa-case-presets");
        std::fs::create_dir_all(&workflows_dir).expect("create workflows dir");
        std::fs::create_dir_all(&presets_dir).expect("create presets dir");
        write_json_file(
            &workflows_dir.join("Anime.json"),
            &serde_json::json!({"interface": {"inputs": ["saved"], "outputs": []}}),
        );
        write_json_file(
            &presets_dir.join("anime.json"),
            &serde_json::json!({"interface": {"inputs": ["preset"], "outputs": []}}),
        );
        set_workflow_lookup_dirs(&state, workflows_dir.clone(), presets_dir.clone()).await;

        // The interface lookup matches names the same way.
        let interface_of = |name: &str| {
            get_workflow_interface(State(state.clone()), axum::extract::Path(name.to_string()))
        };
        let Ok(Json(preset)) = interface_of("anime.json").await else {
            panic!("preset interface resolves");
        };
        assert_eq!(preset["inputs"], serde_json::json!(["preset"]));
        let Ok(Json(saved)) = interface_of("Anime.json").await else {
            panic!("saved interface resolves");
        };
        assert_eq!(saved["inputs"], serde_json::json!(["saved"]));
        let Err(missing) = interface_of("ANIME.json").await else {
            panic!("no file has this exact name");
        };
        assert_eq!(missing.into_response().status(), StatusCode::NOT_FOUND);

        let Ok(preset) = resolve_run_workflow_file(&state, "anime").await else {
            panic!("preset resolves");
        };
        assert_eq!(preset.path, presets_dir.join("anime.json"));
        assert_eq!(preset.workflow_source, WORKFLOW_SOURCE_API_RUN_PRESETS);

        let Ok(saved) = resolve_run_workflow_file(&state, "Anime").await else {
            panic!("saved workflow resolves");
        };
        assert_eq!(saved.path, workflows_dir.join("Anime.json"));
        assert_eq!(saved.workflow_source, WORKFLOW_SOURCE_API_RUN_WORKFLOWS);

        let missing = resolve_run_workflow_file(&state, "ANIME")
            .await
            .err()
            .expect("no file has this exact name");
        assert_eq!(missing.into_response().status(), StatusCode::NOT_FOUND);

        std::fs::remove_dir_all(&workflows_dir).ok();
        std::fs::remove_dir_all(&presets_dir).ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_run_workflow_name_creates_single_job_and_persists_metadata() {
        let data_dir = test_data_dir();
        let state = test_state_with_data_dir(data_dir.clone());
        let mut app = app_router(state.clone());

        let workflows_dir = unique_temp_dir("videnoa-run-workflows");
        let presets_dir = unique_temp_dir("videnoa-run-presets");
        std::fs::create_dir_all(&workflows_dir).expect("create workflows dir");
        std::fs::create_dir_all(&presets_dir).expect("create presets dir");
        set_workflow_lookup_dirs(&state, workflows_dir.clone(), presets_dir.clone()).await;

        let workflow_doc = serde_json::json!({
            "name": "Inner Name Should Not Override",
            "description": "Run API test",
            "workflow": valid_workflow_json()
        });
        write_json_file(&workflows_dir.join("named-run.json"), &workflow_doc);

        let body = serde_json::json!({
            "workflow_name": "named-run",
            "params": {
                "input": "/tmp/input-video.mkv",
                "seed": 42
            }
        });
        let req = Request::builder()
            .method("POST")
            .uri("/api/run")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::CREATED);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let job_id = json["id"]
            .as_str()
            .expect("job id should be present")
            .to_string();
        assert_eq!(json["status"], "queued");
        assert_eq!(
            state.inner.jobs.len(),
            1,
            "run endpoint must create exactly one job"
        );

        let job = state
            .inner
            .jobs
            .get(&job_id)
            .expect("job should remain available");
        assert_eq!(job.workflow_name, "named-run");
        assert_eq!(job.workflow_source, WORKFLOW_SOURCE_API_RUN_WORKFLOWS);
        let params = job.params.as_ref().expect("params should be preserved");
        assert_eq!(
            params.get("input"),
            Some(&serde_json::json!("/tmp/input-video.mkv"))
        );
        assert_eq!(params.get("seed"), Some(&serde_json::json!(42)));

        let conn = Connection::open(data_dir.join("jobs.db")).expect("open jobs db");
        let (workflow_name, workflow_source, params_json): (String, String, Option<String>) = conn
            .query_row(
                "SELECT workflow_name, workflow_source, params_json FROM jobs WHERE id = ?1",
                rusqlite::params![job_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("query run job metadata");

        assert_eq!(workflow_name, "named-run");
        assert_eq!(workflow_source, WORKFLOW_SOURCE_API_RUN_WORKFLOWS);
        let params_value: serde_json::Value = serde_json::from_str(
            &params_json.expect("params_json should be persisted for /api/run"),
        )
        .expect("params_json should deserialize");
        assert_eq!(params_value["input"], "/tmp/input-video.mkv");
        assert_eq!(params_value["seed"], 42);

        let _ = std::fs::remove_dir_all(&workflows_dir);
        let _ = std::fs::remove_dir_all(&presets_dir);
    }

    async fn post_json(
        app: &mut Router,
        uri: &str,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let req = Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = send_request(app, req).await;
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json = if body.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(&body).unwrap()
        };
        (status, json)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_validation_matches_run_without_creating_a_job() {
        let state = test_state();
        let mut app = app_router(state.clone());
        let workflows_dir = unique_temp_dir("videnoa-validate-workflows");
        let presets_dir = unique_temp_dir("videnoa-validate-presets");
        std::fs::create_dir_all(&workflows_dir).expect("create workflows dir");
        std::fs::create_dir_all(&presets_dir).expect("create presets dir");
        set_workflow_lookup_dirs(&state, workflows_dir.clone(), presets_dir.clone()).await;
        write_json_file(
            &workflows_dir.join("valid.json"),
            &serde_json::json!({"workflow": valid_workflow_json()}),
        );
        write_json_file(
            &presets_dir.join("broken.json"),
            &serde_json::json!({"workflow": {"invalid": true}}),
        );

        let (status, body) = post_json(
            &mut app,
            "/api/run/validate",
            serde_json::json!({"workflow_name": "valid"}),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

        let (status, validate_body) = post_json(
            &mut app,
            "/api/run/validate",
            serde_json::json!({"workflow_name": "broken"}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (run_status, run_body) = post_json(
            &mut app,
            "/api/run",
            serde_json::json!({"workflow_name": "broken"}),
        )
        .await;
        assert_eq!(run_status, StatusCode::BAD_REQUEST);
        assert_eq!(validate_body["error"], run_body["error"]);

        let (status, _) = post_json(
            &mut app,
            "/api/run/validate",
            serde_json::json!({"workflow_name": "missing"}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, body) = post_json(
            &mut app,
            "/api/run/validate",
            serde_json::json!({"workflow_name": "valid.json"}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "workflow_name must not include .json suffix");

        assert!(
            state.inner.jobs.is_empty(),
            "validation must not create jobs"
        );
        let _ = std::fs::remove_dir_all(&workflows_dir);
        let _ = std::fs::remove_dir_all(&presets_dir);
    }

    /// A newer Controller may add a request field; this worker must not
    /// reject the whole request for it (v0.1.10 answered 422).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_requests_ignore_fields_a_newer_controller_adds() {
        let state = test_state();
        let mut app = app_router(state.clone());
        let workflows_dir = unique_temp_dir("videnoa-additive-workflows");
        let presets_dir = unique_temp_dir("videnoa-additive-presets");
        std::fs::create_dir_all(&workflows_dir).expect("create workflows dir");
        std::fs::create_dir_all(&presets_dir).expect("create presets dir");
        set_workflow_lookup_dirs(&state, workflows_dir.clone(), presets_dir.clone()).await;
        write_json_file(
            &workflows_dir.join("valid.json"),
            &serde_json::json!({"workflow": valid_workflow_json()}),
        );
        let request = serde_json::json!({
            "workflow_name": "valid",
            "params": {},
            "added_by_a_newer_controller": {"priority": 1},
        });

        let (status, body) = post_json(&mut app, "/api/run/validate", request.clone()).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        let (status, body) = post_json(&mut app, "/api/run", request).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(state.inner.jobs.len(), 1);

        let _ = std::fs::remove_dir_all(&workflows_dir);
        let _ = std::fs::remove_dir_all(&presets_dir);
    }

    /// A Controller decides by the code, not the HTTP status, whether a
    /// rejected run can succeed if retried.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_rejections_carry_a_machine_readable_code() {
        let state = test_state();
        let mut app = app_router(state.clone());
        let workflows_dir = unique_temp_dir("videnoa-coded-workflows");
        let presets_dir = unique_temp_dir("videnoa-coded-presets");
        std::fs::create_dir_all(&workflows_dir).expect("create workflows dir");
        std::fs::create_dir_all(&presets_dir).expect("create presets dir");
        set_workflow_lookup_dirs(&state, workflows_dir.clone(), presets_dir.clone()).await;
        write_json_file(
            &workflows_dir.join("valid.json"),
            &serde_json::json!({"workflow": valid_workflow_json()}),
        );
        write_json_file(
            &workflows_dir.join("broken.json"),
            &serde_json::json!({"workflow": {"invalid": true}}),
        );
        // A directory where the workflow file should be cannot be read.
        std::fs::create_dir_all(workflows_dir.join("unreadable.json")).expect("create dir");

        for (uri, name, status, code) in [
            (
                "/api/run",
                "valid.json",
                StatusCode::BAD_REQUEST,
                "workflow_name_invalid",
            ),
            (
                "/api/run/validate",
                "missing",
                StatusCode::NOT_FOUND,
                "workflow_not_found",
            ),
            (
                "/api/run",
                "missing",
                StatusCode::NOT_FOUND,
                "workflow_not_found",
            ),
            (
                "/api/run",
                "broken",
                StatusCode::BAD_REQUEST,
                "workflow_invalid",
            ),
            (
                "/api/run/validate",
                "broken",
                StatusCode::BAD_REQUEST,
                "workflow_invalid",
            ),
            (
                "/api/run",
                "unreadable",
                StatusCode::INTERNAL_SERVER_ERROR,
                "workflow_unreadable",
            ),
        ] {
            let (actual, body) =
                post_json(&mut app, uri, serde_json::json!({"workflow_name": name})).await;
            assert_eq!(actual, status, "{uri} {name}: {body}");
            assert_eq!(body["code"], code, "{uri} {name}: {body}");
        }

        state.begin_shutdown();
        let (status, body) = post_json(
            &mut app,
            "/api/run",
            serde_json::json!({"workflow_name": "valid"}),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(body["code"], "shutting_down", "{body}");
        assert!(state.inner.jobs.is_empty());

        let _ = std::fs::remove_dir_all(&workflows_dir);
        let _ = std::fs::remove_dir_all(&presets_dir);
    }

    /// A worker whose job store did not open refuses idempotent runs with a
    /// code that says retrying will not help.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn idempotent_runs_without_a_job_store_say_so() {
        let data_dir = test_data_dir();
        std::fs::create_dir_all(data_dir.join("jobs.db")).expect("block the job store");
        let state = test_state_with_data_dir(data_dir.clone());
        assert!(state.ensure_jobs_ready().is_err());
        let mut app = app_router(state);

        let req = Request::builder()
            .method("POST")
            .uri("/api/run")
            .header("content-type", "application/json")
            .header("Idempotency-Key", "store-down")
            .body(Body::from(r#"{"workflow_name":"valid"}"#))
            .unwrap();
        let resp = send_request(&mut app, req).await;
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{json}");
        assert_eq!(json["code"], "job_store_unavailable", "{json}");

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    async fn test_run_workflow_name_rejects_json_suffix() {
        let mut app = test_router();
        let body = serde_json::json!({
            "workflow_name": "named-run.json"
        });

        let req = Request::builder()
            .method("POST")
            .uri("/api/run")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["error"], "workflow_name must not include .json suffix");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_run_workflow_name_prefers_workflows_dir_over_presets_dir() {
        let state = test_state();
        let mut app = app_router(state.clone());

        let workflows_dir = unique_temp_dir("videnoa-run-precedence-workflows");
        let presets_dir = unique_temp_dir("videnoa-run-precedence-presets");
        std::fs::create_dir_all(&workflows_dir).expect("create workflows dir");
        std::fs::create_dir_all(&presets_dir).expect("create presets dir");
        set_workflow_lookup_dirs(&state, workflows_dir.clone(), presets_dir.clone()).await;

        write_json_file(
            &workflows_dir.join("shared-name.json"),
            &serde_json::json!({"workflow": valid_workflow_json()}),
        );
        write_json_file(
            &presets_dir.join("shared-name.json"),
            &serde_json::json!({"workflow": {"invalid": true}}),
        );

        let req = Request::builder()
            .method("POST")
            .uri("/api/run")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::to_vec(&serde_json::json!({"workflow_name": "shared-name"})).unwrap(),
            ))
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::CREATED);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let job_id = json["id"]
            .as_str()
            .expect("job id should be present")
            .to_string();

        let job = state
            .inner
            .jobs
            .get(&job_id)
            .expect("job should exist in memory");
        assert_eq!(job.workflow_source, WORKFLOW_SOURCE_API_RUN_WORKFLOWS);

        let _ = std::fs::remove_dir_all(&workflows_dir);
        let _ = std::fs::remove_dir_all(&presets_dir);
    }

    #[tokio::test]
    async fn test_run_workflow_name_rejects_missing_or_empty_workflow_name() {
        let mut app = test_router();

        let missing_req = Request::builder()
            .method("POST")
            .uri("/api/run")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::to_vec(&serde_json::json!({})).unwrap(),
            ))
            .unwrap();
        let missing_resp = send_request(&mut app, missing_req).await;
        assert_eq!(missing_resp.status(), StatusCode::BAD_REQUEST);

        let missing_body = axum::body::to_bytes(missing_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let missing_json: serde_json::Value = serde_json::from_slice(&missing_body).unwrap();
        assert_eq!(missing_json["error"], "workflow_name is required");

        let empty_req = Request::builder()
            .method("POST")
            .uri("/api/run")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::to_vec(&serde_json::json!({"workflow_name": "   "})).unwrap(),
            ))
            .unwrap();
        let empty_resp = send_request(&mut app, empty_req).await;
        assert_eq!(empty_resp.status(), StatusCode::BAD_REQUEST);

        let empty_body = axum::body::to_bytes(empty_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let empty_json: serde_json::Value = serde_json::from_slice(&empty_body).unwrap();
        assert_eq!(empty_json["error"], "workflow_name is required");
    }

    #[tokio::test]
    async fn test_run_workflow_name_rejects_batch_file_paths_payload() {
        let state = test_state();
        let mut app = app_router(state.clone());

        let req = Request::builder()
            .method("POST")
            .uri("/api/run")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::to_vec(&serde_json::json!({
                    "workflow_name": "shared-name",
                    "file_paths": ["/tmp/a.mkv", "/tmp/b.mkv"]
                }))
                .unwrap(),
            ))
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            state.inner.jobs.len(),
            0,
            "batch payload must not create jobs"
        );
    }

    async fn assert_legacy_node_rejected(node_id: &str, node_type: &str) {
        let mut app = test_router();
        let body = serde_json::json!({
            "workflow": {
                "nodes": [
                    {
                        "id": node_id,
                        "node_type": node_type,
                        "params": {}
                    }
                ],
                "connections": []
            }
        });

        let req = Request::builder()
            .method("POST")
            .uri("/api/jobs")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let resp_body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let err_json: serde_json::Value = serde_json::from_slice(&resp_body).unwrap();
        let err = err_json["error"]
            .as_str()
            .expect("error payload should include message");

        assert!(
            err.contains("workflow validation failed"),
            "expected validation failure prefix, got: {err}"
        );
        assert!(
            err.contains(&format!(
                "failed to instantiate node '{node_id}' of type '{node_type}'"
            )),
            "expected node id + type in error, got: {err}"
        );
        assert!(
            err.contains(&format!("unknown node type: {node_type}")),
            "expected unknown node type detail, got: {err}"
        );
    }

    #[tokio::test]
    async fn test_create_job_rejects_legacy_stream_input_node_type() {
        assert_legacy_node_rejected("legacy_stream", "StreamInput").await;
    }

    #[tokio::test]
    async fn test_create_job_rejects_legacy_jellyfin_input_node_type() {
        assert_legacy_node_rejected("legacy_jellyfin", "JellyfinInput").await;
    }

    #[tokio::test]
    async fn test_list_jobs_returns_created() {
        let state = test_state();
        let mut app = app_router(state.clone());

        let body = serde_json::json!({
            "workflow": valid_workflow_json()
        });
        let req = Request::builder()
            .method("POST")
            .uri("/api/jobs")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let _ = send_request(&mut app, req).await;

        let req = Request::builder()
            .uri("/api/jobs")
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
        assert!(!json.is_empty());
        assert!(json[0].get("workflow_name").is_some());
        assert!(json[0].get("workflow_source").is_some());
        assert!(json[0].get("params").is_some());
        assert!(json[0].get("rerun_of_job_id").is_some());
        assert!(json[0].get("duration_ms").is_some());
    }

    #[tokio::test]
    async fn test_get_job_found() {
        let state = test_state();
        let mut app = app_router(state.clone());

        let body = serde_json::json!({
            "workflow": valid_workflow_json()
        });
        let req = Request::builder()
            .method("POST")
            .uri("/api/jobs")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = send_request(&mut app, req).await;
        let resp_body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let create_json: serde_json::Value = serde_json::from_slice(&resp_body).unwrap();
        let job_id = create_json["id"].as_str().unwrap();

        let req = Request::builder()
            .uri(format!("/api/jobs/{job_id}"))
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["id"], job_id);
    }

    #[tokio::test]
    async fn test_get_job_includes_metadata_for_ad_hoc_job() {
        let state = test_state();
        let mut app = app_router(state.clone());

        let mut workflow = valid_workflow_json();
        workflow
            .as_object_mut()
            .expect("workflow should be object")
            .insert(
                "name".to_string(),
                serde_json::Value::String("Manual Workflow".to_string()),
            );

        let body = serde_json::json!({
            "workflow": workflow,
            "params": {"input": "/tmp/input-video.mkv"}
        });

        let req = Request::builder()
            .method("POST")
            .uri("/api/jobs")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::CREATED);

        let resp_body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let create_json: serde_json::Value = serde_json::from_slice(&resp_body).unwrap();
        let job_id = create_json["id"].as_str().unwrap();

        let req = Request::builder()
            .uri(format!("/api/jobs/{job_id}"))
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["workflow_name"], "Manual Workflow");
        assert_eq!(json["workflow_source"], WORKFLOW_SOURCE_API_JOBS);
        assert_eq!(json["params"]["input"], "/tmp/input-video.mkv");
        assert!(json["rerun_of_job_id"].is_null());
        assert!(json.get("duration_ms").is_some());
    }

    #[tokio::test]
    async fn test_get_batch_job_includes_default_metadata() {
        let state = test_state();
        let mut app = app_router(state.clone());

        let body = serde_json::json!({
            "file_paths": [temp_path_str("video1.mkv")],
            "workflow": valid_workflow_json()
        });

        let req = Request::builder()
            .method("POST")
            .uri("/api/batch")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::CREATED);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let job_id = json["job_ids"][0].as_str().unwrap();

        let req = Request::builder()
            .uri(format!("/api/jobs/{job_id}"))
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["workflow_name"], DEFAULT_WORKFLOW_NAME_API_BATCH);
        assert_eq!(json["workflow_source"], WORKFLOW_SOURCE_API_BATCH);
        assert!(json["params"].is_null());
        assert!(json["rerun_of_job_id"].is_null());
        assert!(json.get("duration_ms").is_some());
    }

    #[tokio::test]
    async fn test_get_job_not_found() {
        let mut app = test_router();
        let req = Request::builder()
            .uri("/api/jobs/nonexistent-id")
            .body(Body::empty())
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_history_deletion_keeps_the_finished_job_visible() {
        let state = test_state();
        let mut job = build_test_job("delete-failure".into(), JobStatus::Queued, None);
        job.workflow =
            serde_json::from_value(serde_json::json!({"nodes":[],"connections":[]})).unwrap();
        let cancel = job.cancel_token.clone();
        insert_test_job(&state, job);
        tokio::time::timeout(
            Duration::from_secs(5),
            run_job(state.clone(), "delete-failure".into()),
        )
        .await
        .unwrap();
        assert_eq!(
            state.inner.jobs.get("delete-failure").unwrap().status,
            JobStatus::Completed
        );
        let persistence = state.inner.jobs_persistence.as_ref().unwrap();
        let conn = Connection::open(persistence.db_path()).unwrap();
        // Deliberate database fault injection: a failed deletion keeps the job.
        conn.execute_batch("CREATE TRIGGER reject_delete BEFORE DELETE ON jobs BEGIN SELECT RAISE(ABORT, 'injected failure'); END;").unwrap();
        assert!(
            delete_job_history(State(state.clone()), Path("delete-failure".into()))
                .await
                .is_err()
        );
        assert!(state.inner.jobs.contains_key("delete-failure"));
        conn.execute_batch("DROP TRIGGER reject_delete;").unwrap();
        assert_eq!(
            delete_job_history(State(state.clone()), Path("delete-failure".into()))
                .await
                .unwrap(),
            StatusCode::NO_CONTENT
        );
        assert!(!cancel.is_cancelled());
        let late_snapshot = build_test_job("delete-failure".into(), JobStatus::Completed, None);
        state.persist_job_transition(&late_snapshot).unwrap();
        assert_eq!(
            persisted_job_status(&state.inner.data_dir, "delete-failure"),
            None
        );
    }

    #[tokio::test]
    async fn preview_extraction_admission_rejects_excess_requests() {
        let state = test_state();
        let cache = state.preview_cache().unwrap();
        let first = cache.extractions.clone().acquire_owned().await.unwrap();
        let second = cache.extractions.clone().acquire_owned().await.unwrap();
        let video_path = state.inner.data_dir.join("synthetic-video.mkv");
        std::fs::write(&video_path, b"admission fixture, never decoded").unwrap();
        let response = extract_frames(
            State(state.clone()),
            Json(ExtractFramesRequest {
                video_path: video_path.to_string_lossy().into_owned(),
                count: 1,
            }),
        )
        .await
        .err()
        .unwrap()
        .into_response();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        drop((first, second));
        assert_eq!(cache.extractions.available_permits(), 2);
    }

    #[tokio::test]
    async fn test_delete_job_history_removes_only_target_row_and_views() {
        let data_dir = test_data_dir();
        let state = test_state_with_data_dir(data_dir.clone());
        let mut app = app_router(state.clone());

        let target_id = format!("delete-target-{}", Uuid::new_v4());
        let target_job = build_test_job(target_id.clone(), JobStatus::Completed, None);
        insert_test_job(&state, target_job);

        let other_id = format!("delete-other-{}", Uuid::new_v4());
        let other_job = build_test_job(other_id.clone(), JobStatus::Failed, None);
        insert_test_job(&state, other_job);

        let req = Request::builder()
            .method("DELETE")
            .uri(format!("/api/jobs/{target_id}"))
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);

        assert!(state.inner.jobs.get(&target_id).is_none());
        assert!(state.inner.jobs.get(&other_id).is_some());

        let req = Request::builder()
            .uri(format!("/api/jobs/{target_id}"))
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        let req = Request::builder()
            .uri("/api/jobs")
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let listed_jobs: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
        assert!(!listed_jobs
            .iter()
            .any(|job| job["id"].as_str() == Some(target_id.as_str())));
        assert!(listed_jobs
            .iter()
            .any(|job| job["id"].as_str() == Some(other_id.as_str())));

        assert_eq!(persisted_job_status(&data_dir, &target_id), None);
        assert_eq!(
            persisted_job_status(&data_dir, &other_id).as_deref(),
            Some("failed")
        );
    }

    async fn get_job_json(app: &mut Router, job_id: &str) -> (StatusCode, serde_json::Value) {
        let req = Request::builder()
            .uri(format!("/api/jobs/{job_id}"))
            .body(Body::empty())
            .unwrap();
        let resp = send_request(app, req).await;
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap_or_default())
    }

    async fn delete_job(app: &mut Router, job_id: &str) -> StatusCode {
        let req = Request::builder()
            .method("DELETE")
            .uri(format!("/api/jobs/{job_id}"))
            .body(Body::empty())
            .unwrap();
        send_request(app, req).await.status()
    }

    async fn create_job_id(app: &mut Router, workflow: serde_json::Value) -> String {
        let (status, json) = post_json(
            app,
            "/api/jobs",
            serde_json::json!({ "workflow": workflow }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{json}");
        json["id"].as_str().unwrap().to_owned()
    }

    #[tokio::test]
    async fn test_delete_job_history_requests_cancel_of_active_job_and_keeps_it() {
        let data_dir = test_data_dir();
        let state = test_state_with_data_dir(data_dir.clone());
        let mut app = app_router(state.clone());

        // A running job with no executor behind it, so it never finishes.
        let active_id = format!("delete-active-{}", Uuid::new_v4());
        let active_job = build_test_job(active_id.clone(), JobStatus::Running, None);
        let cancel_probe = active_job.cancel_token.clone();
        insert_test_job(&state, active_job);

        assert_eq!(
            delete_job(&mut app, &active_id).await,
            StatusCode::NO_CONTENT
        );
        assert!(cancel_probe.is_cancelled());
        assert_eq!(
            persisted_job_status(&data_dir, &active_id).as_deref(),
            Some("running")
        );

        // Repeating the cancel is harmless and keeps the first request.
        let (_, first) = get_job_json(&mut app, &active_id).await;
        assert_eq!(
            delete_job(&mut app, &active_id).await,
            StatusCode::NO_CONTENT
        );
        let (status, job) = get_job_json(&mut app, &active_id).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(job["status"], "running");
        assert_eq!(job["cancel_requested"], true);
        assert_eq!(job["cancel_reason"], "user");
        assert_eq!(job["cancel_requested_at"], first["cancel_requested_at"]);
    }

    async fn post_cancel(app: &mut Router, job_id: &str) -> (StatusCode, serde_json::Value) {
        let req = Request::builder()
            .method("POST")
            .uri(format!("/api/jobs/{job_id}/cancel"))
            .body(Body::empty())
            .unwrap();
        let resp = send_request(app, req).await;
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap_or_default())
    }

    #[tokio::test]
    async fn cancel_route_stops_active_jobs_and_never_deletes_history() {
        let data_dir = test_data_dir();
        let state = test_state_with_data_dir(data_dir.clone());
        let mut app = app_router(state.clone());

        // An active job is asked to stop and kept.
        for status in [JobStatus::Queued, JobStatus::Running] {
            let id = format!("cancel-active-{}", Uuid::new_v4());
            let job = build_test_job(id.clone(), status, None);
            let cancel_probe = job.cancel_token.clone();
            insert_test_job(&state, job);
            let (code, _) = post_cancel(&mut app, &id).await;
            assert_eq!(code, StatusCode::NO_CONTENT);
            assert!(cancel_probe.is_cancelled());
            let (code, job) = get_job_json(&mut app, &id).await;
            assert_eq!(code, StatusCode::OK);
            assert_eq!(job["cancel_requested"], true);
            assert_eq!(job["cancel_reason"], "user");
        }

        // A finished job, such as one that completed since the last poll,
        // answers 409 and keeps its history.
        for status in [
            JobStatus::Completed,
            JobStatus::Failed,
            JobStatus::Cancelled,
        ] {
            let id = format!("cancel-finished-{}", Uuid::new_v4());
            insert_test_job(&state, build_test_job(id.clone(), status, None));
            let (code, body) = post_cancel(&mut app, &id).await;
            assert_eq!(code, StatusCode::CONFLICT, "{body}");
            assert_eq!(body["code"], "job_already_terminal", "{body}");
            assert!(state.inner.jobs.contains_key(&id));
            assert!(persisted_job_status(&data_dir, &id).is_some());
            assert_eq!(get_job_json(&mut app, &id).await.0, StatusCode::OK);

            // DELETE keeps deleting finished history.
            assert_eq!(delete_job(&mut app, &id).await, StatusCode::NO_CONTENT);
            assert_eq!(persisted_job_status(&data_dir, &id), None);
        }

        let (code, body) = post_cancel(&mut app, "missing-job").await;
        assert_eq!(code, StatusCode::NOT_FOUND);
        assert_eq!(body["code"], "job_not_found", "{body}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelling_a_running_job_keeps_it_visible_until_its_executor_exits() {
        // Given: a running job whose node ignores cancellation for a while, as
        // a first TensorRT engine build does.
        let data_dir = test_data_dir();
        let state = test_state_with_data_dir(data_dir.clone());
        let mut app = app_router(state.clone());
        let gate = Uuid::new_v4().to_string();
        let job_id = create_job_id(&mut app, gate_workflow_json(&gate)).await;
        assert!(wait_for_persisted_status(&data_dir, &job_id, "running").await);
        TestGate::named(&gate).wait_until_held().await;

        // When: it is cancelled.
        assert_eq!(delete_job(&mut app, &job_id).await, StatusCode::NO_CONTENT);

        // Then: it stays visible as running with the cancel recorded, and it
        // still holds the GPU permit.
        let (status, job) = get_job_json(&mut app, &job_id).await;
        assert_eq!(status, StatusCode::OK, "a cancelled job must not vanish");
        assert_eq!(job["status"], "running");
        assert_eq!(job["cancel_requested"], true);
        assert_eq!(job["cancel_reason"], "user");
        assert!(job["cancel_requested_at"].is_string(), "{job}");
        assert_eq!(state.inner.gpu_semaphore.available_permits(), 0);

        // When its executor exits, it becomes `cancelled` with the reason, and
        // the GPU permit is free by the time that is visible.
        TestGate::named(&gate).open();
        assert_eq!(
            wait_for_job_terminal_status(&state, &job_id).await,
            JobStatus::Cancelled
        );
        assert_eq!(state.inner.gpu_semaphore.available_permits(), 1);
        let (_, job) = get_job_json(&mut app, &job_id).await;
        assert_eq!(job["status"], "cancelled");
        assert_eq!(job["error"], "job cancelled at user request");
        assert_eq!(job["cancel_reason"], "user");
        assert!(wait_for_persisted_status(&data_dir, &job_id, "cancelled").await);

        // Deleting the finished job removes its history.
        assert_eq!(delete_job(&mut app, &job_id).await, StatusCode::NO_CONTENT);
        assert_eq!(
            get_job_json(&mut app, &job_id).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(persisted_job_status(&data_dir, &job_id), None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelling_a_queued_job_marks_it_cancelled_without_running_it() {
        let data_dir = test_data_dir();
        let state = test_state_with_data_dir(data_dir.clone());
        let mut app = app_router(state.clone());
        let gate = state
            .inner
            .gpu_semaphore
            .clone()
            .acquire_owned()
            .await
            .unwrap();
        let job_id = create_job_id(&mut app, delay_workflow_json(0)).await;

        assert_eq!(delete_job(&mut app, &job_id).await, StatusCode::NO_CONTENT);

        assert_eq!(
            wait_for_job_terminal_status(&state, &job_id).await,
            JobStatus::Cancelled
        );
        let (_, job) = get_job_json(&mut app, &job_id).await;
        assert_eq!(job["started_at"], serde_json::Value::Null);
        assert_eq!(job["error"], "job cancelled at user request");
        assert!(wait_for_persisted_status(&data_dir, &job_id, "cancelled").await);
        drop(gate);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_panicking_job_is_recorded_as_failed() {
        // Given: a job whose node panics.
        let data_dir = test_data_dir();
        let state = test_state_with_data_dir(data_dir.clone());
        let mut app = app_router(state.clone());
        let workflow = serde_json::json!({
            "nodes": [{"id": "boom", "node_type": "test_panic", "params": {}}],
            "connections": []
        });

        // When: it runs.
        let job_id = create_job_id(&mut app, workflow).await;

        // Then: it fails with the panic message instead of staying running,
        // the failure is persisted, and the GPU permit is free again.
        assert_eq!(
            wait_for_job_terminal_status(&state, &job_id).await,
            JobStatus::Failed
        );
        let (_, job) = get_job_json(&mut app, &job_id).await;
        let error = job["error"].as_str().unwrap_or_default();
        assert!(error.contains("job panicked"), "{error}");
        assert!(error.contains("injected node panic"), "{error}");
        assert!(wait_for_persisted_status(&data_dir, &job_id, "failed").await);
        assert_eq!(state.inner.gpu_semaphore.available_permits(), 1);
        assert!(!state.inner.progress_senders.contains_key(&job_id));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn job_model_paths_resolve_against_the_configured_models_dir() {
        // Given: a models_dir outside the working directory holding a model,
        // and a node that fails at run time unless its model_path names an
        // existing file.
        let models_dir = test_data_dir().join("models");
        std::fs::create_dir_all(&models_dir).unwrap();
        std::fs::write(models_dir.join("upscaler.onnx"), b"model").unwrap();
        let mut node_registry = NodeRegistry::new();
        node_registry.register("test_model", |params| {
            let model_path = params
                .get("model_path")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            Ok(Box::new(ModelPathNode {
                model_path: PathBuf::from(model_path),
            }))
        });
        let config = AppConfig {
            paths: crate::config::PathsConfig {
                models_dir: models_dir.clone(),
                ..AppConfig::default().paths
            },
            ..AppConfig::default()
        };
        let state = AppState::new(
            node_registry,
            ModelRegistry::with_builtin_models(models_dir.clone()),
            DashMap::new(),
            config,
            test_config_path(),
            test_data_dir(),
        );
        let mut app = app_router(state.clone());

        // When: jobs name the model relative to models_dir, with and without
        // the "models/" prefix the bundled presets use.
        for model_path in ["upscaler.onnx", "models/upscaler.onnx"] {
            let workflow = serde_json::json!({
                "nodes": [{
                    "id": "model",
                    "node_type": "test_model",
                    "params": {"model_path": model_path}
                }],
                "connections": []
            });
            let job_id = create_job_id(&mut app, workflow).await;

            // Then: the node sees the file under models_dir, and the stored
            // workflow keeps the path as submitted.
            let status = wait_for_job_terminal_status(&state, &job_id).await;
            let (_, job) = get_job_json(&mut app, &job_id).await;
            assert_eq!(status, JobStatus::Completed, "{model_path}: {job}");
            let stored =
                serde_json::to_value(&state.inner.jobs.get(&job_id).unwrap().workflow).unwrap();
            assert_eq!(stored["nodes"][0]["params"]["model_path"], model_path);
        }
        let _ = std::fs::remove_dir_all(models_dir.parent().unwrap());
    }

    #[tokio::test]
    async fn test_rerun_allows_non_completed_statuses_and_creates_new_job() {
        let source_statuses = [
            JobStatus::Queued,
            JobStatus::Running,
            JobStatus::Failed,
            JobStatus::Cancelled,
        ];

        for source_status in source_statuses {
            let state = test_state();
            let mut app = app_router(state.clone());

            let source_id = format!("rerun-source-{}", Uuid::new_v4());
            let source_params = Some(HashMap::from([(
                "seed".to_string(),
                serde_json::json!(source_status as u8),
            )]));
            let source_job =
                build_test_job(source_id.clone(), source_status, source_params.clone());
            insert_test_job(&state, source_job.clone());

            let req = Request::builder()
                .method("POST")
                .uri(format!("/api/jobs/{source_id}/rerun"))
                .body(Body::empty())
                .unwrap();
            let resp = send_request(&mut app, req).await;
            assert_eq!(
                resp.status(),
                StatusCode::CREATED,
                "expected rerun to be allowed for status {source_status:?}"
            );

            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let rerun_id = json["id"]
                .as_str()
                .expect("rerun response should include id")
                .to_string();

            assert_ne!(rerun_id, source_id);
            assert_eq!(json["status"], "queued");
            assert!(json.get("created_at").is_some());

            let rerun_job = state
                .inner
                .jobs
                .get(&rerun_id)
                .expect("rerun job should exist in state");
            assert_eq!(
                rerun_job.rerun_of_job_id.as_deref(),
                Some(source_id.as_str())
            );
            assert_eq!(rerun_job.workflow_name, source_job.workflow_name);
            assert_eq!(rerun_job.workflow_source, source_job.workflow_source);
            assert_eq!(rerun_job.params, source_params);
        }
    }

    #[tokio::test]
    async fn test_rerun_rejects_completed_source_job() {
        let state = test_state();
        let mut app = app_router(state.clone());

        let source_id = format!("rerun-completed-source-{}", Uuid::new_v4());
        let source_job = build_test_job(source_id.clone(), JobStatus::Completed, None);
        insert_test_job(&state, source_job.clone());

        let req = Request::builder()
            .method("POST")
            .uri(format!("/api/jobs/{source_id}/rerun"))
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json["error"],
            format!("{RERUN_COMPLETED_REJECTION}: {source_id}")
        );
        assert_eq!(state.inner.jobs.len(), 1);

        let source_after = state
            .inner
            .jobs
            .get(&source_id)
            .expect("source job should remain present");
        assert_eq!(source_after.status, JobStatus::Completed);
        assert!(source_after.rerun_of_job_id.is_none());
    }

    #[tokio::test]
    async fn test_rerun_preserves_source_row_immutability() {
        let data_dir = test_data_dir();
        let state = test_state_with_data_dir(data_dir.clone());
        let mut app = app_router(state.clone());

        let source_id = format!("rerun-row-source-{}", Uuid::new_v4());
        let mut source_job = build_test_job(
            source_id.clone(),
            JobStatus::Failed,
            Some(HashMap::from([(
                "input".to_string(),
                serde_json::json!("/tmp/source.mkv"),
            )])),
        );
        source_job.rerun_of_job_id = Some("older-ancestor-id".to_string());
        insert_test_job(&state, source_job.clone());

        let conn = Connection::open(data_dir.join("jobs.db")).expect("open jobs db");
        let source_row_before: (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            String,
            String,
        ) = conn
            .query_row(
                "SELECT status, error, params_json, rerun_of_job_id, workflow_name, workflow_source
                 FROM jobs
                 WHERE id = ?1",
                rusqlite::params![source_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .expect("query source row before rerun");

        let req = Request::builder()
            .method("POST")
            .uri(format!("/api/jobs/{source_id}/rerun"))
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::CREATED);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let rerun_id = json["id"]
            .as_str()
            .expect("rerun id should exist")
            .to_string();

        let source_row_after: (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            String,
            String,
        ) = conn
            .query_row(
                "SELECT status, error, params_json, rerun_of_job_id, workflow_name, workflow_source
                 FROM jobs
                 WHERE id = ?1",
                rusqlite::params![source_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .expect("query source row after rerun");
        assert_eq!(source_row_before, source_row_after);

        let rerun_row_rerun_of: Option<String> = conn
            .query_row(
                "SELECT rerun_of_job_id FROM jobs WHERE id = ?1",
                rusqlite::params![rerun_id],
                |row| row.get(0),
            )
            .expect("query rerun row linkage");
        assert_eq!(rerun_row_rerun_of.as_deref(), Some(source_id.as_str()));

        let source_after = state
            .inner
            .jobs
            .get(&source_id)
            .expect("source job should remain in state");
        assert_eq!(source_after.status, JobStatus::Failed);
        assert_eq!(
            source_after.rerun_of_job_id.as_deref(),
            Some("older-ancestor-id")
        );
    }

    async fn wait_for_pending_terminal(state: &AppState, job_id: &str) {
        const POLL_INTERVAL_MS: u64 = 10;
        const MAX_POLLS: usize = (WAIT_BUDGET.as_millis() / POLL_INTERVAL_MS as u128) as usize;

        for _ in 0..MAX_POLLS {
            if state.has_pending_terminal(job_id) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(POLL_INTERVAL_MS)).await;
        }
        panic!("job {job_id} did not enter pending terminal state within timeout");
    }

    /// A terminal write that fails holds the public status at `running` until
    /// `jobs.db` commits on retry, so `/api/jobs` never advertises `completed`
    /// while durable state is still `running`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_a_failed_terminal_write_is_retried() {
        let data_dir = test_data_dir();
        let state = test_state_with_data_dir(data_dir.clone());
        let conn = Connection::open(data_dir.join("jobs.db")).expect("open jobs db");
        // Deliberate database fault injection: the terminal write fails.
        conn.execute_batch(
            "CREATE TRIGGER reject_terminal BEFORE UPDATE ON jobs \
             WHEN NEW.status = 'completed' \
             BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
        )
        .unwrap();
        let mut app = app_router(state.clone());
        let body = serde_json::json!({"workflow": delay_workflow_json(10)});
        let req = Request::builder()
            .method("POST")
            .uri("/api/jobs")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let resp_body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let job_id = serde_json::from_slice::<serde_json::Value>(&resp_body).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        wait_for_pending_terminal(&state, &job_id).await;
        let (_, api_while_failing) = get_job_json(&mut app, &job_id).await;
        assert_eq!(
            api_while_failing["status"], "running",
            "public API must not claim completed before durable persistence: {api_while_failing}"
        );
        assert!(state.inner.progress_senders.contains_key(&job_id));
        let stored: String = conn
            .query_row("SELECT status FROM jobs WHERE id = ?1", [&job_id], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(stored, "running", "the injected fault should have hit");
        assert!(
            state
                .job_store()
                .unwrap()
                .pending_terminal_sidecar_path(&job_id)
                .exists(),
            "failed terminal write should record a durable sidecar"
        );

        conn.execute_batch("DROP TRIGGER reject_terminal;").unwrap();
        assert!(
            wait_for_persisted_status(&data_dir, &job_id, "completed").await,
            "the terminal write should be retried"
        );
        assert_eq!(
            wait_for_job_terminal_status(&state, &job_id).await,
            JobStatus::Completed
        );
        let (_, api_after_recovery) = get_job_json(&mut app, &job_id).await;
        assert_eq!(api_after_recovery["status"], "completed");
        assert!(!state.inner.progress_senders.contains_key(&job_id));
        assert!(!state
            .job_store()
            .unwrap()
            .pending_terminal_sidecar_path(&job_id)
            .exists());
    }

    /// Background retries keep running past 6 backoff steps with capped delay
    /// and heal automatically without a new job submission or shutdown.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_terminal_write_retries_past_six_attempts_and_heals() {
        let data_dir = test_data_dir();
        let state = test_state_with_data_dir(data_dir.clone());
        *state
            .inner
            .terminal_retry_delays_ms
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = vec![5, 10];
        let conn = Connection::open(data_dir.join("jobs.db")).expect("open jobs db");
        conn.execute_batch(
            "CREATE TRIGGER reject_terminal BEFORE UPDATE ON jobs \
             WHEN NEW.status = 'completed' \
             BEGIN SELECT RAISE(ABORT, 'injected prolonged failure'); END;",
        )
        .unwrap();
        let mut app = app_router(state.clone());
        let job_id = create_job_id(&mut app, delay_workflow_json(0)).await;

        wait_for_pending_terminal(&state, &job_id).await;
        tokio::time::timeout(WAIT_BUDGET, async {
            loop {
                let passes = state
                    .inner
                    .unpersisted_terminal
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .retry_passes;
                if passes >= 10 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("retry loop should continue past 6 attempts");

        let (_, still_running) = get_job_json(&mut app, &job_id).await;
        assert_eq!(still_running["status"], "running");
        assert_eq!(
            persisted_job_status(&data_dir, &job_id).as_deref(),
            Some("running")
        );

        conn.execute_batch("DROP TRIGGER reject_terminal;").unwrap();
        assert!(
            wait_for_persisted_status(&data_dir, &job_id, "completed").await,
            "prolonged failure should still heal automatically once SQLite recovers"
        );
        assert_eq!(
            wait_for_job_terminal_status(&state, &job_id).await,
            JobStatus::Completed
        );
        let (_, recovered) = get_job_json(&mut app, &job_id).await;
        assert_eq!(recovered["status"], "completed");
    }

    /// A hard stop while `jobs.db` rejected the terminal update recovers the
    /// completed state on the next start via the atomic sidecar instead of
    /// turning the finished job into `cancelled`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_hard_restart_after_failed_terminal_write_recovers_from_sidecar() {
        let data_dir = test_data_dir();
        let state = test_state_with_data_dir(data_dir.clone());
        let conn = Connection::open(data_dir.join("jobs.db")).expect("open jobs db");
        conn.execute_batch(
            "CREATE TRIGGER reject_terminal BEFORE UPDATE ON jobs \
             WHEN NEW.status = 'completed' \
             BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
        )
        .unwrap();
        let mut app = app_router(state.clone());
        let job_id = create_job_id(&mut app, delay_workflow_json(0)).await;
        wait_for_pending_terminal(&state, &job_id).await;
        assert_eq!(get_job_json(&mut app, &job_id).await.1["status"], "running");
        assert_eq!(
            persisted_job_status(&data_dir, &job_id).as_deref(),
            Some("running")
        );

        // Simulate an ungraceful stop (no begin_shutdown / wait_for_jobs_to_stop)
        // followed by DB recovery before the next process starts.
        let weak = Arc::downgrade(&state.inner);
        drop(app);
        drop(state);
        tokio::time::timeout(WAIT_BUDGET, async {
            while weak.strong_count() > 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("previous instance tasks should release state");
        conn.execute_batch("DROP TRIGGER reject_terminal;").unwrap();
        drop(conn);

        let restarted = test_state_with_data_dir(data_dir.clone());
        restarted.ensure_jobs_ready().unwrap();
        let mut restarted_app = app_router(restarted.clone());
        let (http_status, job_json) = get_job_json(&mut restarted_app, &job_id).await;
        assert_eq!(http_status, StatusCode::OK);
        assert_eq!(job_json["status"], "completed", "{job_json}");
        assert_eq!(
            persisted_job_status(&data_dir, &job_id).as_deref(),
            Some("completed")
        );
    }

    /// A terminal write still failing at shutdown is tried once more then.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_shutdown_writes_a_terminal_state_that_failed_to_persist() {
        let data_dir = test_data_dir();
        let state = test_state_with_data_dir(data_dir.clone());
        let conn = Connection::open(data_dir.join("jobs.db")).expect("open jobs db");
        conn.execute_batch(
            "CREATE TRIGGER reject_terminal BEFORE UPDATE ON jobs \
             WHEN NEW.status = 'completed' \
             BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
        )
        .unwrap();
        let mut app = app_router(state.clone());
        let body = serde_json::json!({"workflow": delay_workflow_json(10)});
        let req = Request::builder()
            .method("POST")
            .uri("/api/jobs")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = send_request(&mut app, req).await;
        let resp_body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let job_id = serde_json::from_slice::<serde_json::Value>(&resp_body).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        wait_for_pending_terminal(&state, &job_id).await;
        assert_eq!(get_job_json(&mut app, &job_id).await.1["status"], "running");

        conn.execute_batch("DROP TRIGGER reject_terminal;").unwrap();
        state.begin_shutdown();
        assert!(state
            .wait_for_jobs_to_stop(Duration::from_millis(100))
            .await
            .is_empty());
        let stored: String = conn
            .query_row("SELECT status FROM jobs WHERE id = ?1", [&job_id], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(stored, "completed");
        assert_eq!(
            get_job_json(&mut app, &job_id).await.1["status"],
            "completed"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_job_lifecycle_is_persisted_to_data_dir_jobs_db() {
        let data_dir = test_data_dir();
        let state = test_state_with_data_dir(data_dir.clone());
        let mut app = app_router(state.clone());

        let mut workflow = delay_workflow_json(350);
        workflow
            .as_object_mut()
            .expect("workflow should be object")
            .insert(
                "name".to_string(),
                serde_json::Value::String("Persisted Delay Workflow".to_string()),
            );

        let body = serde_json::json!({
            "workflow": workflow,
            "params": {
                "seed": 7
            }
        });

        let req = Request::builder()
            .method("POST")
            .uri("/api/jobs")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::CREATED);

        let resp_body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let create_json: serde_json::Value = serde_json::from_slice(&resp_body).unwrap();
        let job_id = create_json["id"].as_str().unwrap().to_string();

        assert!(
            data_dir.join("jobs.db").exists(),
            "expected jobs.db at {}",
            data_dir.join("jobs.db").display()
        );

        assert!(
            wait_for_persisted_status(&data_dir, &job_id, "running").await,
            "expected running transition to be persisted"
        );

        let terminal = wait_for_job_terminal_status(&state, &job_id).await;
        assert_eq!(terminal, JobStatus::Completed);

        assert!(
            wait_for_persisted_status(&data_dir, &job_id, "completed").await,
            "expected completed transition to be persisted"
        );

        let conn = Connection::open(data_dir.join("jobs.db")).expect("open jobs db");
        let (workflow_name, workflow_source, params_json, rerun_of_job_id, started_at, completed_at): (
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT workflow_name, workflow_source, params_json, rerun_of_job_id, started_at, completed_at
                 FROM jobs
                 WHERE id = ?1",
                rusqlite::params![job_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .expect("query persisted metadata");

        assert_eq!(workflow_name, "Persisted Delay Workflow");
        assert_eq!(workflow_source, WORKFLOW_SOURCE_API_JOBS);
        assert!(rerun_of_job_id.is_none());
        assert!(started_at.is_some());
        assert!(completed_at.is_some());

        let params_json = params_json.expect("params_json should be persisted");
        let params_value: serde_json::Value =
            serde_json::from_str(&params_json).expect("params_json should be valid JSON");
        assert_eq!(params_value["seed"], 7);
    }

    #[test]
    fn test_startup_restore_reconciles_running_job_to_cancelled() {
        let data_dir = test_data_dir();
        let initial_state = test_state_with_data_dir(data_dir.clone());

        let workflow: PipelineGraph =
            serde_json::from_value(valid_workflow_json()).expect("workflow should deserialize");
        let created_at = Utc::now() - chrono::Duration::minutes(2);
        let started_at = Some(created_at + chrono::Duration::seconds(5));
        let job_id = format!("restore-{}", Uuid::new_v4());

        let stale_running_job = Job {
            id: job_id.clone(),
            status: JobStatus::Running,
            workflow,
            created_at,
            started_at,
            completed_at: None,
            progress: Some(ProgressUpdate {
                current_frame: 42,
                total_frames: Some(300),
                fps: 12.0,
                eta_seconds: Some(21.5),
            }),
            error: Some("executor interrupted before shutdown".to_string()),
            cancel_token: CancellationToken::new(),
            params: Some(HashMap::from([(
                "input".to_string(),
                serde_json::Value::String("/tmp/input.mkv".to_string()),
            )])),
            workflow_name: "Restore Candidate".to_string(),
            workflow_source: WORKFLOW_SOURCE_API_JOBS.to_string(),
            rerun_of_job_id: Some("older-job-id".to_string()),
            cancel_request: None,
        };

        initial_state
            .persist_job_snapshot(&stale_running_job)
            .expect("persist running snapshot");
        drop(initial_state);

        let restored_state = test_state_with_data_dir(data_dir.clone());
        let restored_job = restored_state
            .inner
            .jobs
            .get(&job_id)
            .expect("job should be restored from persistence");

        assert_eq!(restored_job.status, JobStatus::Cancelled);
        assert_eq!(
            restored_job.cancel_request.map(|request| request.reason),
            Some(CancelReason::Restart)
        );
        assert!(restored_job.completed_at.is_some());
        assert!(restored_job.error.is_some());
        assert!(restored_job
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("transitioned to 'cancelled' for retry safety"));
        assert_eq!(restored_job.workflow_name, "Restore Candidate");
        assert_eq!(restored_job.workflow_source, WORKFLOW_SOURCE_API_JOBS);
        assert_eq!(
            restored_job.rerun_of_job_id.as_deref(),
            Some("older-job-id")
        );

        let conn = Connection::open(data_dir.join("jobs.db")).expect("open jobs db");
        let (status, completed_at_raw, error_raw): (String, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT status, completed_at, error FROM jobs WHERE id = ?1",
                rusqlite::params![job_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("query reconciled row");

        assert_eq!(status, "cancelled");
        assert!(completed_at_raw.is_some());
        assert!(error_raw
            .as_deref()
            .unwrap_or_default()
            .contains("transitioned to 'cancelled' for retry safety"));
    }

    /// Blocks a scalar workflow after its upstream nodes ran, until released.
    struct GateNode {
        reached: Arc<std::sync::atomic::AtomicBool>,
        release: Arc<std::sync::atomic::AtomicBool>,
    }

    impl crate::node::Node for GateNode {
        fn node_type(&self) -> &str {
            "test_gate"
        }
        fn input_ports(&self) -> Vec<crate::node::PortDefinition> {
            vec![crate::node::PortDefinition {
                name: "value".to_string(),
                port_type: PortType::Str,
                required: true,
                default_value: None,
            }]
        }
        fn output_ports(&self) -> Vec<crate::node::PortDefinition> {
            vec![]
        }
        fn execute(
            &mut self,
            _inputs: &std::collections::HashMap<String, crate::types::PortData>,
            _ctx: &crate::node::ExecutionContext,
        ) -> Result<std::collections::HashMap<String, crate::types::PortData>> {
            use std::sync::atomic::Ordering;
            self.reached.store(true, Ordering::SeqCst);
            for _ in 0..1000 {
                if self.release.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Ok(std::collections::HashMap::new())
        }
    }

    /// Read one unmasked server text frame from a raw WebSocket stream.
    async fn read_ws_text_frame(stream: &mut tokio::net::TcpStream) -> serde_json::Value {
        use tokio::io::AsyncReadExt;
        assert_eq!(stream.read_u8().await.unwrap(), 0x81);
        let length = match stream.read_u8().await.unwrap() {
            126 => usize::from(stream.read_u16().await.unwrap()),
            127 => usize::try_from(stream.read_u64().await.unwrap()).unwrap(),
            short => usize::from(short),
        };
        let mut body = vec![0; length];
        stream.read_exact(&mut body).await.unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    /// A Print node usually runs before the editor's WebSocket connects, and
    /// its value was only broadcast live, so it was lost. The socket now
    /// starts with the latest value of every node that already printed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_job_ws_replays_print_values_to_late_subscribers() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let reached = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let mut node_registry = NodeRegistry::new();
        register_all_nodes(&mut node_registry);
        {
            let (reached, release) = (Arc::clone(&reached), Arc::clone(&release));
            node_registry.register("test_gate", move |_params| {
                Ok(Box::new(GateNode {
                    reached: Arc::clone(&reached),
                    release: Arc::clone(&release),
                }))
            });
        }
        let state = AppState::new(
            node_registry,
            ModelRegistry::with_builtin_models(test_models_dir()),
            DashMap::new(),
            AppConfig::default(),
            test_config_path(),
            test_data_dir(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut app = app_router(state.clone());
        let server = tokio::spawn({
            let router = app.clone();
            async move { axum::serve(listener, router).await.unwrap() }
        });

        let workflow = serde_json::json!({
            "nodes": [
                {"id": "text", "node_type": "Constant", "params": {"type": "Str", "value": "hello late subscriber"}},
                {"id": "print", "node_type": "Print", "params": {"value_type": "Str"}},
                {"id": "gate", "node_type": "test_gate", "params": {}}
            ],
            "connections": [
                {"from_node": "text", "from_port": "value", "to_node": "print", "to_port": "value", "port_type": "Str"},
                {"from_node": "print", "from_port": "value", "to_node": "gate", "to_port": "value", "port_type": "Str"}
            ]
        });
        let req = Request::builder()
            .method("POST")
            .uri("/api/jobs")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::to_vec(&serde_json::json!({ "workflow": workflow })).unwrap(),
            ))
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let job_id = serde_json::from_slice::<serde_json::Value>(&body).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !reached.load(Ordering::SeqCst) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the gate node should run after Print");

        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        stream.write_all(format!("GET /api/jobs/{job_id}/ws HTTP/1.1\r\nHost: {address}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n").as_bytes()).await.unwrap();
        let mut headers = Vec::new();
        while !headers.ends_with(b"\r\n\r\n") {
            headers.push(stream.read_u8().await.unwrap());
        }
        assert!(headers.starts_with(b"HTTP/1.1 101"));

        let replayed = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            read_ws_text_frame(&mut stream),
        )
        .await
        .expect("the Print value should be replayed on connect");
        assert_eq!(replayed["type"], "node_debug_value");
        assert_eq!(replayed["node_id"], "print");
        assert!(replayed["value_preview"]
            .as_str()
            .unwrap()
            .contains("hello late subscriber"));

        release.store(true, Ordering::SeqCst);
        assert_eq!(
            wait_for_job_terminal_status(&state, &job_id).await,
            JobStatus::Completed
        );
        drop(stream);
        server.abort();
    }

    #[tokio::test]
    async fn delete_removes_a_persisted_job_that_could_not_be_loaded() {
        // Given: a row that a newer build wrote and this one cannot read.
        let data_dir = test_data_dir();
        let state = test_state_with_data_dir(data_dir.clone());
        let mut app = app_router(state.clone());
        let conn = Connection::open(data_dir.join("jobs.db")).unwrap();
        conn.execute_batch(
            "INSERT INTO jobs (id, status, workflow_json, created_at, workflow_name,
                               workflow_source, updated_at)
             VALUES ('unreadable', 'paused', '{}', '2026-10-01T00:00:00+00:00', 'x',
                     'api_jobs', '2026-10-01T00:00:00+00:00');",
        )
        .unwrap();

        // Then: it is not listed, but DELETE removes it.
        assert_eq!(
            get_job_json(&mut app, "unreadable").await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            delete_job(&mut app, "unreadable").await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(persisted_job_status(&data_dir, "unreadable"), None);
        assert_eq!(
            delete_job(&mut app, "unreadable").await,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn rerun_validates_the_stored_workflow_like_a_new_submission() {
        // Given: a failed job whose stored workflow no longer validates, for
        // example because a node type was removed in an upgrade.
        let state = test_state();
        let mut app = app_router(state.clone());
        let mut source = build_test_job("stale-workflow".into(), JobStatus::Failed, None);
        source.workflow = serde_json::from_value(serde_json::json!({
            "nodes": [{"id": "gone", "node_type": "RemovedNode", "params": {}}],
            "connections": []
        }))
        .unwrap();
        insert_test_job(&state, source);

        // When/then: rerun is rejected up front and creates no job.
        let (status, json) = post_json(
            &mut app,
            "/api/jobs/stale-workflow/rerun",
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
        assert!(
            json["error"]
                .as_str()
                .unwrap_or_default()
                .contains("workflow validation failed"),
            "{json}"
        );
        assert_eq!(state.inner.jobs.len(), 1);
    }

    #[test]
    fn a_second_instance_leaves_a_live_instance_s_data_dir_alone() {
        // Given: a live instance with a running job in its store.
        let data_dir = test_data_dir();
        let live = test_state_with_data_dir(data_dir.clone());
        let job_id = format!("live-{}", Uuid::new_v4());
        let running = build_test_job(job_id.clone(), JobStatus::Running, None);
        live.persist_job_snapshot(&running).unwrap();

        // When: a second instance starts on the same data directory.
        let second = test_state_with_data_dir(data_dir.clone());

        // Then: it refuses to start and has not reconciled the live job.
        for error in [
            second.ensure_auth_ready().unwrap_err().to_string(),
            second.ensure_jobs_ready().unwrap_err().to_string(),
        ] {
            assert!(error.contains("another Videnoa instance"), "{error}");
        }
        assert_eq!(
            persisted_job_status(&data_dir, &job_id).as_deref(),
            Some("running")
        );

        // Once the live instance is gone, the next one takes over.
        drop(second);
        drop(live);
        let next = test_state_with_data_dir(data_dir.clone());
        next.ensure_jobs_ready().unwrap();
        assert_eq!(
            next.inner.jobs.get(&job_id).unwrap().status,
            JobStatus::Cancelled
        );
    }

    /// A downloaded file's path and contents.
    type SeenDownload = Arc<std::sync::Mutex<Option<(PathBuf, Vec<u8>)>>>;

    /// Records the file a Downloader handed it, and what it held, while the
    /// job is still running.
    struct RecordDownloadNode {
        seen: SeenDownload,
    }

    impl crate::node::Node for RecordDownloadNode {
        fn node_type(&self) -> &str {
            "test_record_download"
        }

        fn input_ports(&self) -> Vec<crate::node::PortDefinition> {
            vec![crate::node::PortDefinition {
                name: "path".to_string(),
                port_type: PortType::Path,
                required: true,
                default_value: None,
            }]
        }

        fn output_ports(&self) -> Vec<crate::node::PortDefinition> {
            vec![]
        }

        fn execute(
            &mut self,
            inputs: &std::collections::HashMap<String, crate::types::PortData>,
            _ctx: &crate::node::ExecutionContext,
        ) -> Result<std::collections::HashMap<String, crate::types::PortData>> {
            let Some(crate::types::PortData::Path(path)) = inputs.get("path") else {
                anyhow::bail!("missing path input");
            };
            *self.seen.lock().unwrap() = Some((path.clone(), std::fs::read(path)?));
            Ok(std::collections::HashMap::new())
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_job_downloads_under_the_data_dir_and_removes_the_files_when_it_ends() {
        use std::io::{Read, Write};

        // Given: a URL that serves a small file.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut byte = [0_u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
                )
                .unwrap();
        });
        let seen = SeenDownload::default();
        let mut node_registry = NodeRegistry::new();
        register_all_nodes(&mut node_registry);
        {
            let seen = Arc::clone(&seen);
            node_registry.register("test_record_download", move |_params| {
                Ok(Box::new(RecordDownloadNode {
                    seen: Arc::clone(&seen),
                }))
            });
        }
        let data_dir = test_data_dir();
        let state = AppState::new(
            node_registry,
            ModelRegistry::with_builtin_models(test_models_dir()),
            DashMap::new(),
            AppConfig::default(),
            test_config_path(),
            data_dir.clone(),
        );
        let mut app = app_router(state.clone());

        // When: a job downloads it.
        let workflow = serde_json::json!({
            "nodes": [
                {"id": "url", "node_type": "Constant", "params": {"type": "Str", "value": format!("http://{address}/episode.mkv")}},
                {"id": "download", "node_type": "Downloader", "params": {}},
                {"id": "record", "node_type": "test_record_download", "params": {}}
            ],
            "connections": [
                {"from_node": "url", "from_port": "value", "to_node": "download", "to_port": "url", "port_type": "Str"},
                {"from_node": "download", "from_port": "path", "to_node": "record", "to_port": "path", "port_type": "Path"}
            ]
        });
        let (status, json) = post_json(
            &mut app,
            "/api/jobs",
            serde_json::json!({ "workflow": workflow }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{json}");
        let job_id = json["id"].as_str().unwrap().to_string();
        assert_eq!(
            wait_for_job_terminal_status(&state, &job_id).await,
            JobStatus::Completed
        );
        server.join().unwrap();

        // Then: the file was written under the data directory, not the system
        // temp directory, and is gone once the job ended.
        let (path, bytes) = seen.lock().unwrap().take().expect("the download ran");
        let scratch = data_dir.join(SCRATCH_DIR);
        assert!(path.starts_with(&scratch), "{}", path.display());
        assert_eq!(bytes, b"hello");
        assert!(!path.exists());
        assert_eq!(std::fs::read_dir(&scratch).unwrap().count(), 0);
    }

    #[test]
    fn startup_removes_abandoned_downloads_only_when_it_owns_the_data_dir() {
        // Given: a live instance, and downloads a killed run left behind.
        let data_dir = test_data_dir();
        let live = test_state_with_data_dir(data_dir.clone());
        let scratch = data_dir.join(SCRATCH_DIR);
        let leftover = scratch.join("videnoa-u1000-downloads-abc123");
        std::fs::create_dir_all(leftover.join("0")).unwrap();
        std::fs::write(leftover.join("0/episode.mkv"), b"partial").unwrap();
        std::fs::write(scratch.join("keep.txt"), b"keep").unwrap();

        // When: a second instance fails to take the data directory, nothing
        // is removed, since the live instance may be using it.
        let second = test_state_with_data_dir(data_dir.clone());
        assert!(second.ensure_jobs_ready().is_err());
        drop(second);
        assert!(leftover.join("0/episode.mkv").is_file());

        // When: the next instance owns the data directory, it removes them.
        drop(live);
        let next = test_state_with_data_dir(data_dir.clone());
        next.ensure_jobs_ready().unwrap();
        assert!(!leftover.exists());
        assert!(scratch.join("keep.txt").is_file());
    }

    #[test]
    fn a_restart_removes_staged_outputs_of_jobs_that_were_running() {
        // Given: a job that was running when the worker stopped, writing
        // "Episode 01.mkv" (wired in from a workflow input), with its staged
        // file left beside the output. Beside it: a finished job's staged
        // file, another job's (or another worker's) staged file for the same
        // name, an encode kept after a failed mux, and a staged file from a
        // release that did not name the owning job.
        let data_dir = test_data_dir();
        let media = data_dir.join("media");
        std::fs::create_dir_all(&media).unwrap();
        let running_id = format!("running-{}", Uuid::new_v4());
        let finished_id = format!("finished-{}", Uuid::new_v4());
        let staged = media.join(format!(".Episode 01.{running_id}.a1B2c3.videnoa-video.mkv"));
        let kept = [
            media.join("Episode 01.mkv"),
            media.join(format!(
                ".Episode 02.{finished_id}.a1B2c3.videnoa-video.mkv"
            )),
            media.join(format!(
                ".Episode 01.{running_id}.a1B2c3.videnoa-video.mkv.part"
            )),
            media.join(format!(
                ".Episode 01.{}.a1B2c3.videnoa-video.mkv",
                Uuid::new_v4()
            )),
            media.join(format!(".Episode 01.{running_id}.Zz9900.videnoa-kept.mkv")),
            media.join(".Episode 01.a1B2c3.videnoa-video.mkv"),
        ];
        for file in kept.iter().chain([&staged]) {
            std::fs::write(file, b"partial").unwrap();
        }
        let workflow = |output: Option<&StdPath>| -> PipelineGraph {
            let mut out_params = serde_json::json!({});
            if let Some(output) = output {
                out_params["output_path"] = output.to_string_lossy().into();
            }
            serde_json::from_value(serde_json::json!({
                "nodes": [
                    {"id": "in", "node_type": "WorkflowInput", "params": {}},
                    {"id": "out", "node_type": "VideoOutput", "params": out_params}
                ],
                "connections": [{
                    "from_node": "in", "from_port": "output",
                    "to_node": "out", "to_port": "output_path",
                    "port_type": "Path"
                }]
            }))
            .unwrap()
        };
        let state = test_state_with_data_dir(data_dir.clone());
        let mut running = build_test_job(
            running_id.clone(),
            JobStatus::Running,
            Some(HashMap::from([(
                "output".to_string(),
                serde_json::json!(media.join("Episode 01.mkv")),
            )])),
        );
        running.workflow = workflow(None);
        let mut finished = build_test_job(finished_id.clone(), JobStatus::Failed, None);
        finished.workflow = workflow(Some(&media.join("Episode 02.mkv")));
        state.persist_job_snapshot(&running).unwrap();
        state.persist_job_snapshot(&finished).unwrap();
        drop(state);

        // When: the worker starts again.
        let restarted = test_state_with_data_dir(data_dir.clone());
        restarted.ensure_jobs_ready().unwrap();

        // Then: only the interrupted job's staged file is gone.
        assert!(!staged.exists());
        for file in &kept {
            assert!(file.exists(), "{} must be kept", file.display());
        }
        drop(restarted);
        std::fs::remove_dir_all(&data_dir).ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_stops_active_jobs_and_refuses_new_work() {
        // Given: a running job and a queued one behind it.
        let data_dir = test_data_dir();
        let state = test_state_with_data_dir(data_dir.clone());
        let mut app = app_router(state.clone());
        let gate = Uuid::new_v4().to_string();
        let running = create_job_id(&mut app, gate_workflow_json(&gate)).await;
        let queued = create_job_id(&mut app, delay_workflow_json(0)).await;
        assert!(wait_for_persisted_status(&data_dir, &running, "running").await);
        TestGate::named(&gate).wait_until_held().await;

        // When: the worker begins to shut down, and the running executor
        // exits afterwards.
        state.begin_shutdown();
        TestGate::named(&gate).open();

        // Then: new jobs are refused, and both jobs end as cancelled by the
        // shutdown once their executors exit.
        let (status, json) = post_json(
            &mut app,
            "/api/jobs",
            serde_json::json!({ "workflow": delay_workflow_json(0) }),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{json}");
        assert!(state
            .wait_for_jobs_to_stop(Duration::from_secs(10))
            .await
            .is_empty());
        for id in [&running, &queued] {
            let (_, job) = get_job_json(&mut app, id).await;
            assert_eq!(job["status"], "cancelled", "{job}");
            assert_eq!(job["cancel_reason"], "shutdown", "{job}");
            assert_eq!(job["error"], "job interrupted by worker shutdown", "{job}");
            assert!(wait_for_persisted_status(&data_dir, id, "cancelled").await);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_job_that_outlives_the_shutdown_grace_keeps_its_cancel_reason() {
        // Given: a running job whose node ignores cancellation.
        let data_dir = test_data_dir();
        let state = test_state_with_data_dir(data_dir.clone());
        let mut app = app_router(state.clone());
        let gate = Uuid::new_v4().to_string();
        let job_id = create_job_id(&mut app, gate_workflow_json(&gate)).await;
        assert!(wait_for_persisted_status(&data_dir, &job_id, "running").await);
        TestGate::named(&gate).wait_until_held().await;

        // When: the shutdown grace ends first.
        state.begin_shutdown();
        let left = state
            .wait_for_jobs_to_stop(Duration::from_millis(100))
            .await;

        // Then: the job is reported as still running, and its row records the
        // shutdown so the next start restores it with that reason.
        assert_eq!(left, vec![job_id.clone()]);
        let conn = Connection::open(data_dir.join("jobs.db")).unwrap();
        let (status, reason): (String, Option<String>) = conn
            .query_row(
                "SELECT status, cancel_reason FROM jobs WHERE id = ?1",
                [&job_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "running");
        assert_eq!(reason.as_deref(), Some("shutdown"));
        TestGate::named(&gate).open();
    }

    #[test]
    fn shutdown_cancels_every_job_before_it_writes_to_disk() {
        // Given: two active jobs and a job store whose writes are stalled,
        // as on a busy disk.
        let state = test_state();
        let jobs: Vec<Job> = [JobStatus::Running, JobStatus::Queued]
            .into_iter()
            .map(|status| build_test_job(format!("stall-{}", Uuid::new_v4()), status, None))
            .collect();
        for job in &jobs {
            insert_test_job(&state, job.clone());
        }
        let tokens: Vec<CancellationToken> =
            jobs.iter().map(|job| job.cancel_token.clone()).collect();
        let store = state.job_store().unwrap().clone();
        let stall = store.lock_connection();

        // When: the shutdown begins.
        let shutting_down = state.clone();
        let shutdown = std::thread::spawn(move || shutting_down.begin_shutdown());

        // Then: every job is cancelled at once, before any write completes,
        // so none can start or finish normally while the disk is slow.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !tokens.iter().all(CancellationToken::is_cancelled) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let all_cancelled = tokens.iter().all(CancellationToken::is_cancelled);
        drop(stall);
        shutdown.join().unwrap();
        assert!(
            all_cancelled,
            "a stalled write delayed the shutdown's cancellation"
        );

        // And the requests reach the store once it accepts writes again,
        // without changing the jobs' status there.
        let conn = Connection::open(state.inner.data_dir.join("jobs.db")).unwrap();
        for job in &jobs {
            let (status, reason): (String, Option<String>) = conn
                .query_row(
                    "SELECT status, cancel_reason FROM jobs WHERE id = ?1",
                    [&job.id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(serde_json::json!(status), serde_json::json!(job.status));
            assert_eq!(reason.as_deref(), Some("shutdown"));
        }
    }

    #[test]
    fn the_worker_refuses_to_start_without_its_job_store() {
        // Given: a data directory whose jobs.db cannot be opened.
        let data_dir = test_data_dir();
        std::fs::create_dir_all(data_dir.join("jobs.db")).unwrap();

        // Then: startup reports it instead of running with in-memory jobs.
        let state = test_state_with_data_dir(data_dir);
        let error = state.ensure_jobs_ready().unwrap_err().to_string();
        assert!(error.contains("job store"), "{error}");
    }

    #[tokio::test]
    async fn test_job_ws_serializes_progress_and_debug_events() {
        let progress_event = JobWsEvent::from(ProgressUpdate {
            current_frame: 12,
            total_frames: Some(240),
            fps: 23.5,
            eta_seconds: Some(9.7),
        });
        let progress_json = serde_json::to_value(&progress_event).unwrap();
        assert_eq!(progress_json["type"], "progress");
        assert_eq!(progress_json["current_frame"], 12);
        assert_eq!(progress_json["total_frames"], 240);
        assert_eq!(progress_json["fps"], 23.5);
        assert_eq!(progress_json["eta_seconds"], 9.7);
        assert!(progress_json.get("node_id").is_none());

        let parsed_progress: JobWsEvent = serde_json::from_value(progress_json).unwrap();
        assert_eq!(parsed_progress, progress_event);

        let debug_event = JobWsEvent::from(NodeDebugValueEvent {
            node_id: "print_1".to_string(),
            node_type: "Print".to_string(),
            value_preview: "hello".to_string(),
            truncated: false,
            preview_max_chars: 512,
        });
        let debug_json = serde_json::to_value(&debug_event).unwrap();
        assert_eq!(debug_json["type"], "node_debug_value");
        assert_eq!(debug_json["node_id"], "print_1");
        assert_eq!(debug_json["node_type"], "Print");
        assert_eq!(debug_json["value_preview"], "hello");
        assert_eq!(debug_json["truncated"], false);
        assert_eq!(debug_json["preview_max_chars"], 512);
        assert!(debug_json.get("current_frame").is_none());

        let parsed_debug: JobWsEvent = serde_json::from_value(debug_json).unwrap();
        assert_eq!(parsed_debug, debug_event);
    }

    #[test]
    fn test_print_preview_throttle_per_node() {
        let window = std::time::Duration::from_millis(PRINT_PREVIEW_THROTTLE_MS);
        let start = std::time::Instant::now();

        let mut job_a_throttle = NodeDebugEventThrottle::new(window);
        assert!(job_a_throttle.should_emit("node-a", start));
        assert!(
            !job_a_throttle.should_emit("node-a", start + std::time::Duration::from_millis(149))
        );
        assert!(job_a_throttle.should_emit("node-b", start + std::time::Duration::from_millis(149)));
        assert!(job_a_throttle.should_emit("node-a", start + std::time::Duration::from_millis(150)));
        assert!(
            !job_a_throttle.should_emit("node-b", start + std::time::Duration::from_millis(298))
        );
        assert!(job_a_throttle.should_emit("node-b", start + std::time::Duration::from_millis(299)));

        let mut job_b_throttle = NodeDebugEventThrottle::new(window);
        assert!(job_b_throttle.should_emit("node-a", start + std::time::Duration::from_millis(1)));
    }

    #[test]
    fn test_estimate_input_fps_from_second_frame_ignores_first_frame_delay() {
        let started_at = Instant::now();
        let delayed_first_frame = started_at + Duration::from_secs(10);
        let (baseline, first_fps) =
            estimate_input_fps_from_second_frame(None, 1, delayed_first_frame);
        assert_eq!(first_fps, 0.0);

        let (_baseline, second_fps) = estimate_input_fps_from_second_frame(
            baseline,
            2,
            delayed_first_frame + Duration::from_secs(1),
        );
        assert!((second_fps - 1.0).abs() < 0.01);
    }

    #[test]
    fn test_estimate_input_fps_from_second_frame_resets_when_frame_counter_rewinds() {
        let started_at = Instant::now();
        let (baseline, _) = estimate_input_fps_from_second_frame(None, 5, started_at);
        let (rewound_baseline, rewound_fps) =
            estimate_input_fps_from_second_frame(baseline, 2, started_at + Duration::from_secs(1));
        assert_eq!(rewound_fps, 0.0);

        let (_, resumed_fps) = estimate_input_fps_from_second_frame(
            rewound_baseline,
            3,
            started_at + Duration::from_secs(2),
        );
        assert!((resumed_fps - 1.0).abs() < 0.01);
    }

    #[tokio::test]
    async fn test_list_nodes() {
        let mut app = test_router();
        let req = Request::builder()
            .uri("/api/nodes")
            .body(Body::empty())
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
        assert_eq!(json.len(), crate::descriptor::all_node_descriptors().len());
        let node_types: Vec<&str> = json
            .iter()
            .map(|n| n["node_type"].as_str().unwrap())
            .collect();
        assert!(!node_types.contains(&"ColorSpace"));
        assert!(!node_types.contains(&"SceneDetect"));
        assert!(node_types.contains(&"Downloader"));
        assert!(node_types.contains(&"PathDivider"));
        assert!(node_types.contains(&"PathJoiner"));
        assert!(node_types.contains(&"StringReplace"));
        assert!(node_types.contains(&"StringTemplate"));
        assert!(node_types.contains(&"TypeConversion"));
        assert!(node_types.contains(&"HttpRequest"));
        assert!(node_types.contains(&"Print"));
        assert!(node_types.contains(&"VideoInput"));
        assert!(node_types.contains(&"SuperResolution"));
        assert!(node_types.contains(&"VideoOutput"));
        assert!(node_types.contains(&"Constant"));
        assert!(node_types.contains(&"WorkflowInput"));
        assert!(node_types.contains(&"WorkflowOutput"));
        assert!(node_types.contains(&"Workflow"));

        let downloader = json
            .iter()
            .find(|node| node["node_type"] == "Downloader")
            .expect("Downloader descriptor should be present");
        let outputs = downloader["outputs"]
            .as_array()
            .expect("Downloader outputs should be an array");
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0]["name"], "path");
    }

    #[tokio::test]
    async fn test_list_models() {
        let dir = unique_temp_dir("videnoa-list-models-empty");
        std::fs::create_dir_all(&dir).unwrap();
        let state = test_state();
        state.inner.config.write().await.paths.models_dir = dir.clone();
        let mut app = app_router(state);
        let req = Request::builder()
            .uri("/api/models")
            .body(Body::empty())
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
        assert_eq!(json.len(), 3);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_list_models_discovers_per_request_and_follows_models_dir() {
        let dir_a = unique_temp_dir("videnoa-list-models-a");
        let dir_b = unique_temp_dir("videnoa-list-models-b");
        let data_dir = unique_temp_dir("videnoa-list-models-data");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();

        let mut config = AppConfig::default();
        config.paths.models_dir = dir_a.clone();
        let state = app_state_with_config(config, data_dir.join("config.toml"), data_dir.clone());
        let mut app = app_router(state.clone());

        async fn fetch_models(app: &mut Router) -> Vec<serde_json::Value> {
            let req = Request::builder()
                .uri("/api/models")
                .body(Body::empty())
                .unwrap();
            let resp = send_request(app, req).await;
            assert_eq!(resp.status(), StatusCode::OK);
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            serde_json::from_slice::<Vec<serde_json::Value>>(&body).unwrap()
        }

        assert_eq!(fetch_models(&mut app).await.len(), 3);

        // Add models after startup; listing must see them without a restart.
        std::fs::write(dir_a.join("custom_sr.onnx"), b"fake").unwrap();
        std::fs::write(dir_a.join("custom_rife_v4.25.onnx"), b"fake").unwrap();
        let models = fetch_models(&mut app).await;
        assert_eq!(models.len(), 5);
        let sr = models
            .iter()
            .find(|m| m["name"] == "custom_sr")
            .expect("custom_sr should be discovered");
        assert_eq!(sr["model_type"], "SuperResolution");
        let rife = models
            .iter()
            .find(|m| m["name"] == "custom_rife_v4.25")
            .expect("custom_rife_v4.25 should be discovered");
        assert_eq!(rife["model_type"], "FrameInterpolation");

        // Switch models_dir at runtime; listing must reflect the new directory.
        std::fs::write(dir_b.join("switched_model.onnx"), b"fake").unwrap();
        state.inner.config.write().await.paths.models_dir = dir_b.clone();
        let models = fetch_models(&mut app).await;
        assert_eq!(models.len(), 4);
        assert!(models.iter().any(|m| m["name"] == "switched_model"));
        assert!(!models.iter().any(|m| m["name"] == "custom_sr"));

        // Removing a model file drops it from subsequent listings.
        std::fs::remove_file(dir_b.join("switched_model.onnx")).unwrap();
        assert_eq!(fetch_models(&mut app).await.len(), 3);

        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    async fn test_list_presets() {
        let presets_dir = unique_temp_dir("videnoa-list-presets");
        std::fs::create_dir_all(&presets_dir).unwrap();
        write_json_file(
            &presets_dir.join("test-preset.json"),
            &serde_json::json!({
                "name": "Test Preset",
                "description": "A test preset",
                "workflow": {"nodes": [], "connections": []}
            }),
        );

        let state = test_state();
        state.inner.config.write().await.paths.presets_dir = presets_dir.clone();
        let mut app = app_router(state);

        let req = Request::builder()
            .uri("/api/presets")
            .body(Body::empty())
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
        assert_eq!(json.len(), 1);
        assert_eq!(json[0]["id"], "test-preset");
        assert_eq!(json[0]["name"], "Test Preset");
        assert!(json[0]["workflow"].is_object());

        let _ = std::fs::remove_dir_all(&presets_dir);
    }

    #[tokio::test]
    async fn test_create_batch() {
        let state = test_state();
        let mut app = app_router(state.clone());

        let body = serde_json::json!({
            "file_paths": [temp_path_str("video1.mkv"), temp_path_str("video2.mp4")],
            "workflow": valid_workflow_json()
        });

        let req = Request::builder()
            .method("POST")
            .uri("/api/batch")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::CREATED);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["total"], 2);
        assert_eq!(json["job_ids"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn test_create_batch_empty_paths() {
        let mut app = test_router();
        let body = serde_json::json!({
            "file_paths": [],
            "workflow": valid_workflow_json()
        });

        let req = Request::builder()
            .method("POST")
            .uri("/api/batch")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    fn persisted_job_count(state: &AppState) -> i64 {
        let persistence = state.inner.jobs_persistence.as_ref().unwrap();
        let conn = Connection::open(persistence.db_path()).unwrap();
        conn.query_row("SELECT COUNT(*) FROM jobs", [], |row| row.get(0))
            .unwrap()
    }

    async fn post_batch(
        state: &AppState,
        file_paths: Vec<String>,
        workflow: serde_json::Value,
    ) -> (StatusCode, String) {
        let mut app = app_router(state.clone());
        let body = serde_json::json!({ "file_paths": file_paths, "workflow": workflow });
        let req = Request::builder()
            .method("POST")
            .uri("/api/batch")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = send_request(&mut app, req).await;
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).to_string())
    }

    #[tokio::test]
    async fn a_batch_whose_fixed_output_would_overwrite_a_file_of_the_batch_is_refused() {
        let state = all_nodes_state();
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("A.mp4");
        let b = dir.path().join("B.mp4");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let path = |path: &StdPath| path.to_str().unwrap().to_owned();
        let workflow = |output: &str| {
            serde_json::json!({
                "nodes": [
                    {"id": "input", "node_type": "VideoInput", "params": {"path": "placeholder.mkv"}},
                    {"id": "output", "node_type": "VideoOutput", "params": {"output_path": output}}
                ],
                "connections": [frames_edge("input", "output"), source_path_edge("input", "output")]
            })
        };

        // The output is another entry's input: job A would replace B.
        let (status, body) =
            post_batch(&state, vec![path(&a), path(&b)], workflow(&path(&b))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("input of the same batch"), "{body}");

        // Every entry writes the same file.
        let shared = dir.path().join("shared.mkv");
        let (status, body) =
            post_batch(&state, vec![path(&a), path(&b)], workflow(&path(&shared))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("another job in the same batch"), "{body}");

        assert!(state.inner.jobs.is_empty(), "no job may be queued");
        assert!(state.inner.batch_outputs.is_empty());
        assert_eq!(std::fs::read(&b).unwrap(), b"b");

        // A fixed output is fine for a batch of one.
        let (status, body) = post_batch(&state, vec![path(&a)], workflow(&path(&shared))).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");

        // An output computed from each input is claimed when its job encodes.
        let edge = |from: &str, from_port: &str, to: &str, to_port: &str, port_type: &str| {
            serde_json::json!({"from_node": from, "from_port": from_port, "to_node": to,
                               "to_port": to_port, "port_type": port_type})
        };
        let per_input = serde_json::json!({
            "nodes": [
                {"id": "input", "node_type": "VideoInput", "params": {"path": "placeholder.mkv"}},
                {"id": "divide", "node_type": "PathDivider", "params": {}},
                {"id": "name", "node_type": "StringTemplate",
                 "params": {"num_input": 1, "template": "{str0}.out.mkv"}},
                {"id": "join", "node_type": "PathJoiner", "params": {}},
                // Left from before `output_path` was wired; the connection wins.
                {"id": "output", "node_type": "VideoOutput", "params": {"output_path": path(&b)}}
            ],
            "connections": [
                frames_edge("input", "output"), source_path_edge("input", "output"),
                edge("input", "source_path", "divide", "path", "Path"),
                edge("divide", "parent_path", "join", "parent_path", "Path"),
                edge("divide", "file_stem", "name", "str0", "Str"),
                edge("name", "value", "join", "file_name", "Str"),
                edge("join", "path", "output", "output_path", "Path")
            ]
        });
        let (status, body) = post_batch(&state, vec![path(&a), path(&b)], per_input).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert!(body.contains("\"total\":2"), "{body}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_create_batch_starts_nothing_when_a_later_entry_is_invalid() {
        // Test-only factory: the real VideoInput accepts any path at validation
        // time, so reject one marker path to force a failure on the second entry.
        const REJECTED: &str = "rejected-by-test-factory.mkv";
        let mut node_registry = NodeRegistry::new();
        register_all_nodes(&mut node_registry);
        node_registry.register("VideoInput", |params| {
            let path = params
                .get("path")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            if path.ends_with(REJECTED) {
                anyhow::bail!("test factory rejects {path}");
            }
            Ok(Box::new(crate::nodes::video_input::VideoInputNode::new(
                &params,
            )?))
        });
        let state = AppState::new(
            node_registry,
            ModelRegistry::with_builtin_models(test_models_dir()),
            DashMap::new(),
            AppConfig::default(),
            test_config_path(),
            test_data_dir(),
        );
        let workflow = serde_json::json!({
            "nodes": [
                {"id": "input", "node_type": "VideoInput", "params": {}},
                {"id": "output", "node_type": "VideoOutput", "params": {"output_path": temp_path_str("batch-out.mkv")}}
            ],
            "connections": [frames_edge("input", "output"), source_path_edge("input", "output")]
        });

        let (status, body) = post_batch(
            &state,
            vec![temp_path_str("batch-ok.mkv"), temp_path_str(REJECTED)],
            workflow,
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body.contains(REJECTED),
            "error should name the entry: {body}"
        );
        assert!(state.inner.jobs.is_empty(), "no batch job may be started");
        assert_eq!(persisted_job_count(&state), 0, "no batch job may be stored");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_create_batch_rolls_back_when_a_later_entry_fails_to_persist() {
        let state = test_state();
        let persistence = state.inner.jobs_persistence.as_ref().unwrap();
        let conn = Connection::open(persistence.db_path()).unwrap();
        // Deliberate database fault injection: the second insert fails.
        conn.execute_batch(
            "CREATE TRIGGER reject_second_job BEFORE INSERT ON jobs \
             WHEN (SELECT COUNT(*) FROM jobs) >= 1 \
             BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
        )
        .unwrap();

        let (status, body) = post_batch(
            &state,
            vec![temp_path_str("video1.mkv"), temp_path_str("video2.mkv")],
            valid_workflow_json(),
        )
        .await;

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert!(state.inner.jobs.is_empty(), "no batch job may be started");
        assert_eq!(
            persisted_job_count(&state),
            0,
            "jobs stored before the failure must be rolled back"
        );
    }

    #[tokio::test]
    async fn test_extract_frames_missing_file() {
        let mut app = test_router();
        let body = serde_json::json!({
            "video_path": temp_path_str("nonexistent-video-file-12345.mkv"),
            "count": 3
        });

        let req = Request::builder()
            .method("POST")
            .uri("/api/preview/extract")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(json["error"].as_str().unwrap().contains("not found"));
    }

    /// On Windows `dir.join("C:x.json")` escapes `dir` and any `:` (`anime: 2x.json`)
    /// targets an NTFS alternate data stream instead of a `.json` file. Other
    /// platforms keep accepting colons so existing workflows stay usable.
    #[test]
    fn workflow_names_reject_drive_prefixes_and_windows_colons() {
        assert!(sanitize_workflow_filename("C:evil.json").is_err());
        assert!(sanitize_workflow_filename(" c:evil.json").is_err());
        assert!(validate_run_workflow_name(Some("C:evil")).is_err());
        assert_eq!(
            sanitize_workflow_filename("anime: 2x.json").is_err(),
            cfg!(windows)
        );
        assert_eq!(
            sanitize_workflow_filename("foo.json:stream").is_err(),
            cfg!(windows)
        );
        assert_eq!(
            validate_run_workflow_name(Some("anime: 2x")).is_err(),
            cfg!(windows)
        );
        assert!(sanitize_workflow_filename("anime - 2x.json").is_ok());
        assert!(validate_run_workflow_name(Some("anime - 2x")).is_ok());
    }

    #[tokio::test]
    async fn test_save_workflow_rejects_drive_prefix_and_windows_colons() {
        let dir = unique_temp_dir("videnoa-wf-colon");
        let mut app = app_router(workflow_test_state(dir.clone()));

        let drive_prefix = serde_json::json!({
            "name": "C:evil",
            "description": "",
            "workflow": {"nodes": [], "connections": []}
        });
        let (status, _) = post_workflow(&mut app, drive_prefix).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        for body in [
            serde_json::json!({
                "name": "anime: 2x",
                "description": "",
                "workflow": {"nodes": [], "connections": []}
            }),
            serde_json::json!({
                "name": "valid",
                "filename": "valid:stream.json",
                "description": "",
                "workflow": {"nodes": [], "connections": []}
            }),
        ] {
            let (status, _) = post_workflow(&mut app, body.clone()).await;
            assert_eq!(status == StatusCode::BAD_REQUEST, cfg!(windows), "{body}");
        }

        if cfg!(windows) {
            assert!(
                !dir.exists(),
                "rejected saves must not create workflow files or streams"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn extract_frames_is_refused_during_shutdown() {
        let state = test_state();
        let mut app = app_router(state.clone());
        state.begin_shutdown();
        let (status, json) = post_json(
            &mut app,
            "/api/preview/extract",
            serde_json::json!({
                "video_path": temp_path_str("nonexistent-video-file-12345.mkv"),
                "count": 3
            }),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{json}");
        assert_eq!(json["code"], "shutting_down", "{json}");
    }

    /// A batch larger than the queue is refused before any entry is cloned
    /// and validated, so an oversized body costs no per-entry work.
    #[tokio::test]
    async fn oversized_batch_is_refused_before_validation() {
        let mut app = test_router();
        let file_paths: Vec<String> = (0..=MAX_ACTIVE_JOBS)
            .map(|index| format!("/media/{index}.mkv"))
            .collect();
        // This workflow fails validation, so a 400 would show that entries
        // were validated before the size check.
        let (status, json) = post_json(
            &mut app,
            "/api/batch",
            serde_json::json!({
                "file_paths": file_paths,
                "workflow": {"nodes": [{"id": "x", "node_type": "NoSuchNode", "params": {}}], "connections": []}
            }),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{json}");
        assert_eq!(json["code"], "queue_full", "{json}");
    }

    #[tokio::test]
    async fn test_extract_frames_invalid_count() {
        let mut app = test_router();
        let body = serde_json::json!({
            "video_path": temp_path_str("some_video.mkv"),
            "count": 0
        });

        let req = Request::builder()
            .method("POST")
            .uri("/api/preview/extract")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn test_serve_preview_frame_not_found() {
        let mut app = test_router();
        let req = Request::builder()
            .uri("/api/preview/frames/nonexistent-session/frame_0001.png")
            .body(Body::empty())
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_process_frame_session_not_found() {
        let mut app = test_router();
        let body = serde_json::json!({
            "preview_id": "nonexistent-session",
            "frame_index": 0,
            "workflow": {"nodes": [], "connections": []}
        });

        let req = Request::builder()
            .method("POST")
            .uri("/api/preview/process")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    async fn list_preset_ids(app: &mut Router) -> Vec<String> {
        let req = Request::builder()
            .uri("/api/presets")
            .body(Body::empty())
            .unwrap();
        let resp = send_request(app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
        let mut ids: Vec<String> = json
            .iter()
            .map(|preset| preset["id"].as_str().unwrap().to_string())
            .collect();
        ids.sort();
        ids
    }

    /// `/api/run` resolves presets from the configured directory on every
    /// request, so the list must come from the same place: a startup snapshot
    /// keeps listing the old directory after `presets_dir` changes.
    #[tokio::test]
    async fn test_list_presets_follows_the_configured_presets_dir() {
        let state = test_state();
        let mut app = app_router(state.clone());
        let first = unique_temp_dir("videnoa-presets-first");
        let second = unique_temp_dir("videnoa-presets-second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let preset = |name: &str| {
            serde_json::json!({
                "name": name,
                "description": "",
                "workflow": {"nodes": [], "connections": []}
            })
        };
        write_json_file(&first.join("alpha.json"), &preset("Alpha"));
        write_json_file(&second.join("beta.json"), &preset("Beta"));

        state.inner.config.write().await.paths.presets_dir = first.clone();
        assert_eq!(list_preset_ids(&mut app).await, vec!["alpha"]);

        write_json_file(&first.join("gamma.json"), &preset("Gamma"));
        assert_eq!(list_preset_ids(&mut app).await, vec!["alpha", "gamma"]);

        state.inner.config.write().await.paths.presets_dir = second.clone();
        assert_eq!(list_preset_ids(&mut app).await, vec!["beta"]);

        let _ = std::fs::remove_dir_all(&first);
        let _ = std::fs::remove_dir_all(&second);
    }

    /// Presets created through the API had UUID ids, lived only in memory and
    /// could never be run by name; nothing called the endpoint, so it is gone.
    #[tokio::test]
    async fn test_presets_cannot_be_created_through_the_api() {
        let mut app = test_router();
        let body = serde_json::json!({
            "name": "My Custom Preset",
            "description": "Custom workflow",
            "workflow": {"nodes": [], "connections": []}
        });
        let req = Request::builder()
            .method("POST")
            .uri("/api/presets")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    fn fs_test_state(models_dir: PathBuf) -> AppState {
        let mut node_registry = NodeRegistry::new();
        node_registry.register("test_source", |_params| {
            Ok(Box::new(TestNode {
                node_type: "test_source".to_string(),
                inputs: vec![],
                outputs: vec![],
            }))
        });
        let model_registry = ModelRegistry::with_builtin_models(test_models_dir());
        let config = AppConfig {
            paths: crate::config::PathsConfig {
                models_dir,
                trt_cache_dir: temp_path("trt_cache"),
                presets_dir: temp_path("videnoa-test-presets-nonexistent"),
                workflows_dir: temp_path("videnoa-test-workflows-nonexistent"),
            },
            ..AppConfig::default()
        };
        AppState::new(
            node_registry,
            model_registry,
            DashMap::new(),
            config,
            test_config_path(),
            test_data_dir(),
        )
    }

    // Assembles a minimal ONNX protobuf (Add node, 2 float32[1,3] inputs, 1 output)
    // using raw prost wire encoding since server crate can't access videnoa's generated proto types.
    fn build_test_onnx_bytes() -> Vec<u8> {
        use prost::encoding::*;

        fn embed(field: u32, msg: &[u8], buf: &mut Vec<u8>) {
            encode_key(field, WireType::LengthDelimited, buf);
            encode_varint(msg.len() as u64, buf);
            buf.extend_from_slice(msg);
        }

        fn encode_value_info(name: &str) -> Vec<u8> {
            let mut dim1 = Vec::new();
            int64::encode(1, &1i64, &mut dim1);
            let mut dim3 = Vec::new();
            int64::encode(1, &3i64, &mut dim3);

            let mut shape = Vec::new();
            embed(1, &dim1, &mut shape);
            embed(1, &dim3, &mut shape);

            let mut tensor = Vec::new();
            int32::encode(1, &1i32, &mut tensor); // elem_type = FLOAT
            embed(2, &shape, &mut tensor);

            let mut type_proto = Vec::new();
            embed(1, &tensor, &mut type_proto); // oneof tensor_type

            let mut vi = Vec::new();
            string::encode(1, &name.to_string(), &mut vi);
            embed(2, &type_proto, &mut vi);
            vi
        }

        let vi_a = encode_value_info("A");
        let vi_b = encode_value_info("B");
        let vi_c = encode_value_info("C");

        let mut node = Vec::new();
        string::encode(1, &"A".to_string(), &mut node);
        string::encode(1, &"B".to_string(), &mut node);
        string::encode(2, &"C".to_string(), &mut node);
        string::encode(3, &"add_0".to_string(), &mut node);
        string::encode(4, &"Add".to_string(), &mut node);

        let mut init = Vec::new();
        let mut dims_packed = Vec::new();
        encode_varint(1, &mut dims_packed);
        encode_varint(3, &mut dims_packed);
        embed(1, &dims_packed, &mut init); // dims: [1, 3]
        int32::encode(2, &1i32, &mut init); // data_type = FLOAT
        string::encode(8, &"B".to_string(), &mut init);

        let mut opset = Vec::new();
        int64::encode(2, &17i64, &mut opset);

        let mut graph = Vec::new();
        embed(1, &node, &mut graph);
        embed(5, &init, &mut graph);
        embed(11, &vi_a, &mut graph);
        embed(11, &vi_b, &mut graph);
        embed(12, &vi_c, &mut graph);

        let mut buf = Vec::new();
        int64::encode(1, &8i64, &mut buf);
        string::encode(2, &"test".to_string(), &mut buf);
        string::encode(3, &"1.0".to_string(), &mut buf);
        embed(7, &graph, &mut buf);
        embed(8, &opset, &mut buf);

        buf
    }

    #[tokio::test]
    async fn test_inspect_model_valid() {
        let dir = std::env::temp_dir().join(format!("videnoa-inspect-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("test_model.onnx"), build_test_onnx_bytes()).unwrap();

        let state = fs_test_state(dir.clone());
        let mut app = app_router(state);

        let req = Request::builder()
            .uri("/api/models/test_model.onnx/inspect")
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["ir_version"], 8);
        assert_eq!(json["opset_version"], 17);
        assert_eq!(json["producer_name"], "test");
        assert_eq!(json["op_count"], 1);
        assert_eq!(json["param_count"], 3);
        assert!(json["inputs"].as_array().unwrap().len() >= 2);
        assert!(!json["outputs"].as_array().unwrap().is_empty());
        assert_eq!(json["nodes"][0]["op_type"], "Add");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_inspect_model_path_traversal() {
        let dir = std::env::temp_dir().join(format!("videnoa-inspect-trav-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let state = fs_test_state(dir.clone());
        let mut app = app_router(state);

        let req = Request::builder()
            .uri("/api/models/..%2F..%2Fetc%2Fpasswd/inspect")
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_inspect_model_not_found() {
        let dir = std::env::temp_dir().join(format!("videnoa-inspect-nf-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let state = fs_test_state(dir.clone());
        let mut app = app_router(state);

        let req = Request::builder()
            .uri("/api/models/nonexistent.onnx/inspect")
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_inspect_model_does_not_hold_config_read_lock_during_onnx_inspection() {
        let dir = unique_temp_dir("videnoa-inspect-lock");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("test_model.onnx"), b"stub").unwrap();
        let state = fs_test_state(dir.clone());

        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let inspect_state = state.clone();
        let task = tokio::spawn(async move {
            inspect_model_with(inspect_state, "test_model.onnx".to_string(), move |_path| {
                let _ = started_tx.send(());
                let _ = release_rx.blocking_recv();
                Ok(ModelInspection {
                    ir_version: 8,
                    opset_version: 17,
                    producer_name: "test".to_string(),
                    producer_version: "1.0".to_string(),
                    domain: String::new(),
                    model_version: 1,
                    doc_string: String::new(),
                    inputs: Vec::new(),
                    outputs: Vec::new(),
                    nodes: Vec::new(),
                    param_count: 0,
                    op_count: 0,
                })
            })
            .await
        });

        started_rx.await.expect("inspection task should start");
        let write_guard = state.inner.config.try_write();
        let _ = release_tx.send(());
        assert!(
            write_guard.is_ok(),
            "inspect_model must not hold config.read() across blocking ONNX inspection"
        );
        drop(write_guard);
        assert!(task.await.unwrap().is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    struct StalledWsSink;

    impl futures_util::Sink<Message> for StalledWsSink {
        type Error = axum::Error;

        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::result::Result<(), Self::Error>> {
            std::task::Poll::Pending
        }

        fn start_send(
            self: std::pin::Pin<&mut Self>,
            _item: Message,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::result::Result<(), Self::Error>> {
            std::task::Poll::Pending
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::result::Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    impl futures_util::Stream for StalledWsSink {
        type Item = std::result::Result<Message, axum::Error>;

        fn poll_next(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            std::task::Poll::Pending
        }
    }

    #[tokio::test]
    async fn handle_ws_times_out_stalled_replay_send() {
        let (_tx, rx) = broadcast::channel(4);
        let replay = vec![JobWsEvent::Progress {
            current_frame: 1,
            total_frames: Some(10),
            fps: 1.0,
            eta_seconds: None,
        }];
        let result = tokio::time::timeout(
            Duration::from_millis(500),
            handle_ws_with(StalledWsSink, rx, replay, Duration::from_millis(30)),
        )
        .await;
        assert!(
            result.is_ok(),
            "stalled replay send must time out instead of hanging"
        );
    }

    #[tokio::test]
    async fn handle_ws_times_out_stalled_live_send() {
        let (tx, rx) = broadcast::channel(4);
        tx.send(JobWsEvent::Progress {
            current_frame: 2,
            total_frames: Some(10),
            fps: 2.0,
            eta_seconds: None,
        })
        .unwrap();
        let result = tokio::time::timeout(
            Duration::from_millis(500),
            handle_ws_with(StalledWsSink, rx, Vec::new(), Duration::from_millis(30)),
        )
        .await;
        assert!(
            result.is_ok(),
            "stalled live send must time out instead of hanging"
        );
    }

    #[tokio::test]
    async fn test_fs_list_models_dir() {
        let dir = std::env::temp_dir().join(format!("videnoa-fs-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("model_a.onnx"), b"fake").unwrap();
        std::fs::write(dir.join("model_b.onnx"), b"fake").unwrap();
        std::fs::create_dir_all(dir.join("subdir")).unwrap();
        std::fs::write(dir.join(".hidden"), b"secret").unwrap();

        let state = fs_test_state(dir.clone());
        let mut app = app_router(state);

        let req = Request::builder()
            .uri("/api/fs/list?base=models")
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let entries: Vec<FsEntry> = serde_json::from_slice(&body).unwrap();

        assert!(entries[0].is_dir, "directories should come first");
        assert_eq!(entries[0].name, "subdir");

        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"model_a.onnx"));
        assert!(names.contains(&"model_b.onnx"));
        assert!(!names.contains(&".hidden"), "hidden files must be excluded");

        for entry in &entries {
            assert!(entry.path.starts_with("models/"));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_fs_list_with_prefix() {
        let dir = std::env::temp_dir().join(format!("videnoa-fs-prefix-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("RealESRGAN_x4.onnx"), b"fake").unwrap();
        std::fs::write(dir.join("RealCUGAN_x2.onnx"), b"fake").unwrap();
        std::fs::write(dir.join("RIFE_v4.onnx"), b"fake").unwrap();

        let state = fs_test_state(dir.clone());
        let mut app = app_router(state);

        let req = Request::builder()
            .uri("/api/fs/list?base=models&prefix=Real")
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let entries: Vec<FsEntry> = serde_json::from_slice(&body).unwrap();

        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|e| e.name.starts_with("Real")));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_fs_list_unknown_base() {
        let mut app = test_router();
        let req = Request::builder()
            .uri("/api/fs/list?base=../../etc")
            .body(Body::empty())
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn test_fs_list_traversal_blocked() {
        let dir = std::env::temp_dir().join(format!("videnoa-fs-trav-{}", std::process::id()));
        // An existing sibling target, so the traversal check is reached on every
        // platform instead of short-circuiting on a missing `/etc`.
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::create_dir_all(dir.join("outside")).unwrap();
        std::fs::write(dir.join("outside").join("secret.txt"), b"secret").unwrap();

        let state = fs_test_state(dir.join("models"));
        let mut app = app_router(state);

        let req = Request::builder()
            .uri("/api/fs/list?base=models&prefix=../outside/secret.txt")
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_fs_list_nonexistent_base_dir() {
        let state = fs_test_state(temp_path("videnoa-nonexistent-dir-xyz"));
        let mut app = app_router(state);

        let req = Request::builder()
            .uri("/api/fs/list?base=models")
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let entries: Vec<FsEntry> = serde_json::from_slice(&body).unwrap();
        assert!(entries.is_empty());
    }

    #[tokio::test]
    async fn test_fs_list_default_base_is_models() {
        let dir = std::env::temp_dir().join(format!("videnoa-fs-default-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("test.onnx"), b"fake").unwrap();

        let state = fs_test_state(dir.clone());
        let mut app = app_router(state);

        let req = Request::builder()
            .uri("/api/fs/list")
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let entries: Vec<FsEntry> = serde_json::from_slice(&body).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "test.onnx");
        assert_eq!(entries[0].path, "models/test.onnx");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_browse_fs_tmp() {
        let mut app = test_router();
        let req = Request::builder()
            .uri("/api/fs/browse?path=/tmp")
            .body(Body::empty())
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let _: Vec<FsEntry> = serde_json::from_slice(&body).unwrap();
    }

    #[tokio::test]
    async fn test_browse_fs_tilde() {
        let mut app = test_router();
        let req = Request::builder()
            .uri("/api/fs/browse?path=~")
            .body(Body::empty())
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let entries: Vec<FsEntry> = serde_json::from_slice(&body).unwrap();
        assert!(!entries.is_empty());

        if let Some(first) = entries.first() {
            assert!(StdPath::new(&first.path).is_absolute(), "{}", first.path);
            assert!(!first.path.starts_with(r"\\?\"), "{}", first.path);
        }
    }

    #[test]
    fn verbatim_browse_input_uses_backslash_separators() {
        // Windows ignores `/` after a `\\?\` prefix, so a verbatim path saved
        // by an older UI (`...\test data/`) must be repaired before browsing.
        assert_eq!(
            repair_verbatim_separators(r"\\?\G:\videnoa\test data/"),
            r"\\?\G:\videnoa\test data\"
        );
        assert_eq!(
            repair_verbatim_separators(r"\\?\UNC\server\share/dir/"),
            r"\\?\UNC\server\share\dir\"
        );
        assert_eq!(
            repair_verbatim_separators("G:/videnoa/test data/"),
            "G:/videnoa/test data/"
        );
        assert_eq!(repair_verbatim_separators("/home/user/"), "/home/user/");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn test_browse_fs_accepts_verbatim_input_and_returns_plain_paths() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("test data")).unwrap();
        std::fs::write(dir.path().join("test data").join("clip.mkv"), b"x").unwrap();
        // `canonicalize` yields the `\\?\` form on Windows; the old UI appended `/`.
        let verbatim = format!(
            "{}/",
            dir.path()
                .join("test data")
                .canonicalize()
                .unwrap()
                .display()
        );
        assert!(verbatim.starts_with(r"\\?\"), "{verbatim}");
        let query: String = verbatim
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() {
                    char::from(b).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect();

        let mut app = test_router();
        let req = Request::builder()
            .uri(format!("/api/fs/browse?path={query}"))
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let entries: Vec<FsEntry> = serde_json::from_slice(&body).unwrap();

        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(entries.len(), 1, "{verbatim}: {names:?}");
        assert_eq!(entries[0].name, "clip.mkv");
        assert!(!entries[0].path.starts_with(r"\\?\"), "{}", entries[0].path);
        assert!(
            entries[0].path.ends_with(r"test data\clip.mkv"),
            "{}",
            entries[0].path
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_browse_fs_denied_proc() {
        let mut app = test_router();
        let req = Request::builder()
            .uri("/api/fs/browse?path=/proc")
            .body(Body::empty())
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_browse_fs_denied_sys() {
        let mut app = test_router();
        let req = Request::builder()
            .uri("/api/fs/browse?path=/sys")
            .body(Body::empty())
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn test_browse_fs_nonexistent() {
        let mut app = test_router();
        let req = Request::builder()
            .uri("/api/fs/browse?path=/nonexistent_path_xyz_123")
            .body(Body::empty())
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let entries: Vec<FsEntry> = serde_json::from_slice(&body).unwrap();
        assert!(entries.is_empty());
    }

    fn percent_encode_query_value(value: &str) -> String {
        value
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                    char::from(b).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect()
    }

    #[tokio::test]
    async fn test_browse_fs_filters_by_prefix_before_truncation() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..220 {
            std::fs::write(dir.path().join(format!("a_{i:03}.txt")), b"x").unwrap();
        }
        std::fs::create_dir(dir.path().join("Z_Folder")).unwrap();
        std::fs::write(dir.path().join("z_target.mkv"), b"x").unwrap();
        std::fs::write(dir.path().join(".z_hidden"), b"x").unwrap();

        let encoded_dir = percent_encode_query_value(&dir.path().to_string_lossy());
        let mut app = test_router();

        // Without prefix: truncated to 200 entries, so z_target.mkv is cut off.
        let req = Request::builder()
            .uri(format!("/api/fs/browse?path={encoded_dir}"))
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let all_entries: Vec<FsEntry> = serde_json::from_slice(&body).unwrap();
        assert_eq!(all_entries.len(), 200);
        assert!(!all_entries.iter().any(|e| e.name == "z_target.mkv"));

        // With prefix=z_: filtered case-insensitively BEFORE truncation, dirs first.
        let req = Request::builder()
            .uri(format!("/api/fs/browse?path={encoded_dir}&prefix=z_"))
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let filtered: Vec<FsEntry> = serde_json::from_slice(&body).unwrap();
        let names: Vec<&str> = filtered.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["Z_Folder", "z_target.mkv"]);
        assert!(filtered[0].is_dir);
        assert!(!filtered[1].is_dir);

        // Uppercase prefix matches lowercase filename.
        let req = Request::builder()
            .uri(format!("/api/fs/browse?path={encoded_dir}&prefix=Z_T"))
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let upper: Vec<FsEntry> = serde_json::from_slice(&body).unwrap();
        assert_eq!(upper.len(), 1);
        assert_eq!(upper[0].name, "z_target.mkv");

        // Empty prefix behaves like omitted prefix.
        let req = Request::builder()
            .uri(format!("/api/fs/browse?path={encoded_dir}&prefix="))
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let empty_prefix: Vec<FsEntry> = serde_json::from_slice(&body).unwrap();
        assert_eq!(empty_prefix.len(), 200);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_fs_list_reports_symlinked_directory_as_dir() {
        let dir = tempfile::tempdir().unwrap();
        let real_subdir = dir.path().join("real_subdir");
        let real_file = dir.path().join("real_file.onnx");
        std::fs::create_dir(&real_subdir).unwrap();
        std::fs::write(&real_file, b"fake").unwrap();
        std::os::unix::fs::symlink(&real_subdir, dir.path().join("linked_subdir")).unwrap();
        std::os::unix::fs::symlink(&real_file, dir.path().join("linked_file.onnx")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("missing"), dir.path().join("broken_link"))
            .unwrap();

        let state = fs_test_state(dir.path().to_path_buf());
        let mut app = app_router(state);

        let req = Request::builder()
            .uri("/api/fs/list?base=models")
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let entries: Vec<FsEntry> = serde_json::from_slice(&body).unwrap();

        let linked_dir = entries
            .iter()
            .find(|e| e.name == "linked_subdir")
            .expect("linked_subdir should be listed");
        assert!(
            linked_dir.is_dir,
            "symlinked directory must report is_dir=true"
        );

        let linked_file = entries
            .iter()
            .find(|e| e.name == "linked_file.onnx")
            .expect("linked_file.onnx should be listed");
        assert!(!linked_file.is_dir);

        let broken = entries
            .iter()
            .find(|e| e.name == "broken_link")
            .expect("broken_link should not crash listing");
        assert!(!broken.is_dir);

        // Directories (including symlinked ones) sort ahead of files.
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(&names[..2], &["linked_subdir", "real_subdir"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_browse_fs_reports_symlinked_directory_as_dir() {
        let dir = tempfile::tempdir().unwrap();
        let real_subdir = dir.path().join("real_subdir");
        let real_file = dir.path().join("real_file.mkv");
        std::fs::create_dir(&real_subdir).unwrap();
        std::fs::write(&real_file, b"fake").unwrap();
        std::os::unix::fs::symlink(&real_subdir, dir.path().join("linked_subdir")).unwrap();
        std::os::unix::fs::symlink(&real_file, dir.path().join("linked_file.mkv")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("missing"), dir.path().join("broken_link"))
            .unwrap();

        let encoded_dir = percent_encode_query_value(&dir.path().to_string_lossy());
        let mut app = test_router();

        let req = Request::builder()
            .uri(format!("/api/fs/browse?path={encoded_dir}"))
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let entries: Vec<FsEntry> = serde_json::from_slice(&body).unwrap();

        let linked_dir = entries
            .iter()
            .find(|e| e.name == "linked_subdir")
            .expect("linked_subdir should be listed");
        assert!(
            linked_dir.is_dir,
            "symlinked directory must report is_dir=true"
        );

        let linked_file = entries
            .iter()
            .find(|e| e.name == "linked_file.mkv")
            .expect("linked_file.mkv should be listed");
        assert!(!linked_file.is_dir);

        assert!(!entries.iter().any(|e| e.name == "broken_link"));

        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "linked_subdir",
                "real_subdir",
                "linked_file.mkv",
                "real_file.mkv"
            ]
        );
    }

    fn workflow_test_state(workflows_dir: PathBuf) -> AppState {
        let mut node_registry = NodeRegistry::new();
        node_registry.register("test_source", |_params| {
            Ok(Box::new(TestNode {
                node_type: "test_source".to_string(),
                inputs: vec![],
                outputs: vec![],
            }))
        });
        let model_registry = ModelRegistry::with_builtin_models(test_models_dir());
        let config = AppConfig {
            paths: crate::config::PathsConfig {
                models_dir: test_models_dir(),
                trt_cache_dir: temp_path("trt_cache"),
                presets_dir: temp_path("videnoa-test-presets-nonexistent"),
                workflows_dir,
            },
            ..AppConfig::default()
        };
        AppState::new(
            node_registry,
            model_registry,
            DashMap::new(),
            config,
            test_config_path(),
            test_data_dir(),
        )
    }

    #[tokio::test]
    async fn test_list_workflows_empty() {
        let dir = std::env::temp_dir().join(format!("videnoa-wf-empty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let state = workflow_test_state(dir.clone());
        let mut app = app_router(state);

        let req = Request::builder()
            .uri("/api/workflows")
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let entries: Vec<WorkflowEntry> = serde_json::from_slice(&body).unwrap();
        assert!(entries.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_save_and_list_workflows() {
        let dir = std::env::temp_dir().join(format!("videnoa-wf-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let state = workflow_test_state(dir.clone());
        let mut app = app_router(state);

        let body = serde_json::json!({
            "name": "My Workflow",
            "description": "Test workflow",
            "workflow": {
                "nodes": [],
                "connections": [],
                "interface": {
                    "inputs": [{"name": "video", "type": "VideoFrames"}]
                }
            }
        });

        let req = Request::builder()
            .method("POST")
            .uri("/api/workflows")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::CREATED);

        let resp_body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let created: WorkflowEntry = serde_json::from_slice(&resp_body).unwrap();
        assert_eq!(created.name, "My Workflow");
        assert!(created.has_interface);
        assert!(created.filename.ends_with(".json"));

        let req = Request::builder()
            .uri("/api/workflows")
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let entries: Vec<WorkflowEntry> = serde_json::from_slice(&body).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "My Workflow");
        assert_eq!(entries[0].description, "Test workflow");
        assert!(entries[0].has_interface);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_save_and_delete_workflow() {
        let dir = std::env::temp_dir().join(format!("videnoa-wf-del-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let state = workflow_test_state(dir.clone());
        let mut app = app_router(state);

        let body = serde_json::json!({
            "name": "Deletable",
            "description": "Will be deleted",
            "workflow": {"nodes": [], "connections": []}
        });

        let req = Request::builder()
            .method("POST")
            .uri("/api/workflows")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::CREATED);

        let resp_body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let created: serde_json::Value = serde_json::from_slice(&resp_body).unwrap();
        let filename = created["filename"].as_str().unwrap();

        let req = Request::builder()
            .method("DELETE")
            .uri(format!("/api/workflows/{filename}"))
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);

        let req = Request::builder()
            .uri("/api/workflows")
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let entries: Vec<WorkflowEntry> = serde_json::from_slice(&body).unwrap();
        assert!(entries.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_save_workflow_path_traversal() {
        let dir = std::env::temp_dir().join(format!("videnoa-wf-trav-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let state = workflow_test_state(dir.clone());
        let mut app = app_router(state);

        let body = serde_json::json!({
            "name": "../etc/passwd",
            "description": "malicious",
            "workflow": {"nodes": [], "connections": []}
        });

        let req = Request::builder()
            .method("POST")
            .uri("/api/workflows")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn post_workflow(
        app: &mut Router,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let req = Request::builder()
            .method("POST")
            .uri("/api/workflows")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = send_request(app, req).await;
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    fn saved_description(path: &StdPath) -> String {
        let doc: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        doc["description"].as_str().unwrap().to_string()
    }

    /// "Save as" with a name that already exists must not replace that file
    /// silently; the editor asks first and then resends with `overwrite`.
    #[tokio::test]
    async fn test_save_workflow_is_create_only_unless_overwrite_is_set() {
        let dir = unique_temp_dir("videnoa-wf-create-only");
        let mut app = app_router(workflow_test_state(dir.clone()));
        let save = |description: &str, overwrite: Option<bool>| {
            let mut body = serde_json::json!({
                "name": "Dup",
                "description": description,
                "workflow": {"nodes": [], "connections": []}
            });
            if let Some(overwrite) = overwrite {
                body["overwrite"] = serde_json::json!(overwrite);
            }
            body
        };

        let (status, _) = post_workflow(&mut app, save("first", None)).await;
        assert_eq!(status, StatusCode::CREATED);

        let (status, json) = post_workflow(&mut app, save("second", None)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(json["code"], "workflow_exists");
        let (status, json) = post_workflow(&mut app, save("second", Some(false))).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(json["code"], "workflow_exists");
        assert_eq!(saved_description(&dir.join("Dup.json")), "first");

        let (status, _) = post_workflow(&mut app, save("third", Some(true))).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(saved_description(&dir.join("Dup.json")), "third");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn creating_a_saved_workflow_publishes_only_complete_files() {
        let dir = unique_temp_dir("videnoa-wf-create-atomic");
        std::fs::create_dir_all(&dir).expect("create workflows dir");
        let path = dir.join("new.json");
        let names = || -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(&dir)
                .expect("list workflows dir")
                .map(|entry| entry.expect("entry").file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };

        // A write cut short before publication leaves nothing behind.
        drop(stage_workflow_file(&path, b"{\"partial\":").expect("stage"));
        assert!(names().is_empty());

        write_new_workflow_file(&path, br#"{"v":1}"#).expect("create");
        assert_eq!(std::fs::read(&path).unwrap(), br#"{"v":1}"#);

        // An existing file is a conflict and stays as it was.
        let error = write_new_workflow_file(&path, br#"{"v":2}"#).expect_err("exists");
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&path).unwrap(), br#"{"v":1}"#);
        assert_eq!(names(), ["new.json"]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Overwriting must not truncate the old file in place: a failed write
    /// would otherwise destroy the only copy. A hard link to the old file
    /// still reads the old content only if the new one was renamed over it.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_save_workflow_overwrite_replaces_the_file_instead_of_truncating_it() {
        let dir = unique_temp_dir("videnoa-wf-overwrite-atomic");
        let mut app = app_router(workflow_test_state(dir.clone()));
        let body = |description: &str| {
            serde_json::json!({
                "name": "Atomic",
                "description": description,
                "workflow": {"nodes": [], "connections": []},
                "overwrite": true
            })
        };

        let (status, _) = post_workflow(&mut app, body("old")).await;
        assert_eq!(status, StatusCode::CREATED);
        let link = dir.join("old-copy.link");
        std::fs::hard_link(dir.join("Atomic.json"), &link).unwrap();

        let (status, _) = post_workflow(&mut app, body("new")).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(saved_description(&dir.join("Atomic.json")), "new");
        assert_eq!(saved_description(&link), "old");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".videnoa-save"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_save_workflow_overwrite_supports_245_byte_cjk_filename() {
        let dir = unique_temp_dir("videnoa-wf-long-cjk");
        let mut app = app_router(workflow_test_state(dir.clone()));
        let name = "测".repeat(80);
        let filename = format!("{name}.json");
        assert_eq!(filename.len(), 245);

        let create_body = serde_json::json!({
            "name": name,
            "description": "first",
            "workflow": {"nodes": [], "connections": []}
        });
        let (status, _) = post_workflow(&mut app, create_body).await;
        assert_eq!(status, StatusCode::CREATED);

        let overwrite_body = serde_json::json!({
            "name": name,
            "description": "second",
            "workflow": {"nodes": [], "connections": []},
            "overwrite": true
        });
        let (status, _) = post_workflow(&mut app, overwrite_body).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(saved_description(&dir.join(&filename)), "second");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `/api/run` looks a name up in `workflows_dir` before `presets_dir`, so a
    /// saved workflow named like a preset would silently run instead of it.
    #[tokio::test]
    async fn test_save_workflow_rejects_a_preset_run_name() {
        let dir = unique_temp_dir("videnoa-wf-preset-name");
        let presets_dir = unique_temp_dir("videnoa-wf-preset-name-presets");
        std::fs::create_dir_all(&presets_dir).unwrap();
        write_json_file(
            &presets_dir.join("interpolation-2x.json"),
            &serde_json::json!({
                "name": "Interpolation 2x",
                "description": "",
                "workflow": {"nodes": [], "connections": []}
            }),
        );
        let state = workflow_test_state(dir.clone());
        state.inner.config.write().await.paths.presets_dir = presets_dir.clone();
        let mut app = app_router(state);

        for body in [
            serde_json::json!({"name": "interpolation-2x"}),
            serde_json::json!({"name": "interpolation-2x.json", "overwrite": true}),
            serde_json::json!({"name": "Mine", "filename": "interpolation-2x.json", "overwrite": true}),
        ] {
            let mut body = body;
            body["description"] = serde_json::json!("");
            body["workflow"] = serde_json::json!({"nodes": [], "connections": []});
            let (status, json) = post_workflow(&mut app, body.clone()).await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert_eq!(json["code"], "workflow_name_is_preset", "{body}");
            assert!(json["error"].as_str().unwrap().contains("interpolation-2x"));
        }
        assert!(!dir.join("interpolation-2x.json").exists());

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&presets_dir);
    }

    #[tokio::test]
    async fn test_list_presets_and_save_workflow_resolve_relative_presets_dir_via_asset_base() {
        let exe_dir = std::env::current_exe()
            .expect("current exe")
            .parent()
            .expect("exe parent dir")
            .to_path_buf();
        let relative_presets = tempfile::Builder::new()
            .prefix("videnoa-rel-presets-")
            .tempdir_in(&exe_dir)
            .expect("create temp presets dir under exe dir");
        let relative_name = relative_presets
            .path()
            .file_name()
            .expect("dir name")
            .to_os_string();
        assert!(
            !std::path::Path::new(&relative_name).exists(),
            "relative preset dir must not exist in cwd"
        );
        write_json_file(
            &relative_presets.path().join("bundled-preset.json"),
            &serde_json::json!({
                "name": "Bundled Preset",
                "description": "Resolved relative to exe dir",
                "workflow": {"nodes": [], "connections": []}
            }),
        );

        let workflows_dir = unique_temp_dir("videnoa-rel-presets-wf");
        let state = workflow_test_state(workflows_dir.clone());
        state.inner.config.write().await.paths.presets_dir = PathBuf::from(&relative_name);
        let mut app = app_router(state);

        assert_eq!(list_preset_ids(&mut app).await, vec!["bundled-preset"]);

        let (status, json) = post_workflow(
            &mut app,
            serde_json::json!({
                "name": "bundled-preset",
                "description": "",
                "workflow": {"nodes": [], "connections": []}
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{json}");
        assert_eq!(json["code"], "workflow_name_is_preset", "{json}");

        let _ = std::fs::remove_dir_all(&workflows_dir);
    }

    /// Save targets the file the workflow was loaded from. A file copied on
    /// disk keeps the original's JSON `name`; saving the copy by name would
    /// overwrite the original.
    #[tokio::test]
    async fn test_save_workflow_writes_the_given_filename() {
        let dir = unique_temp_dir("videnoa-wf-by-filename");
        std::fs::create_dir_all(&dir).unwrap();
        let doc = serde_json::json!({
            "name": "Original",
            "description": "untouched",
            "workflow": {"nodes": [], "connections": []}
        });
        write_json_file(&dir.join("Original.json"), &doc);
        write_json_file(&dir.join("copy.json"), &doc);
        let mut app = app_router(workflow_test_state(dir.clone()));

        let (status, json) = post_workflow(
            &mut app,
            serde_json::json!({
                "name": "Original",
                "filename": "copy.json",
                "overwrite": true,
                "description": "edited copy",
                "workflow": {"nodes": [], "connections": []}
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(json["filename"], "copy.json");
        assert_eq!(json["name"], "Original");
        assert_eq!(saved_description(&dir.join("copy.json")), "edited copy");
        assert_eq!(saved_description(&dir.join("Original.json")), "untouched");

        for filename in ["../escape.json", "nested/x.json", "no-extension", ""] {
            let (status, _) = post_workflow(
                &mut app,
                serde_json::json!({
                    "name": "Original",
                    "filename": filename,
                    "overwrite": true,
                    "description": "",
                    "workflow": {"nodes": [], "connections": []}
                }),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "filename {filename:?}");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_create_job_video_pipeline_with_params() {
        let mut node_registry = NodeRegistry::new();
        register_all_nodes(&mut node_registry);
        let model_registry = ModelRegistry::with_builtin_models(test_models_dir());
        let state = AppState::new(
            node_registry,
            model_registry,
            DashMap::new(),
            AppConfig::default(),
            test_config_path(),
            test_data_dir(),
        );
        let mut app = app_router(state.clone());

        let body = serde_json::json!({
            "workflow": {
                "nodes": [
                    {"id": "input", "node_type": "VideoInput", "params": {"path": temp_path_str("nonexistent.mp4")}},
                    {"id": "sr", "node_type": "SuperResolution", "params": {"model_path": temp_path_str("model.onnx"), "scale": 2, "tile_size": 0}},
                    {"id": "output", "node_type": "VideoOutput", "params": {
                        "output_path": temp_path_str("out.mp4"), "codec": "libx265", "crf": 18,
                        "pixel_format": "yuv420p10le", "width": 1920, "height": 1080
                    }}
                ],
                "connections": [
                    {"from_node": "input", "from_port": "frames", "to_node": "sr", "to_port": "frames", "port_type": "VideoFrames"},
                    {"from_node": "sr", "from_port": "frames", "to_node": "output", "to_port": "frames", "port_type": "VideoFrames"},
                    {"from_node": "input", "from_port": "source_path", "to_node": "output", "to_port": "source_path", "port_type": "Path"}
                ]
            },
            "params": {"greeting": "hello"}
        });

        let req = Request::builder()
            .method("POST")
            .uri("/api/jobs")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::CREATED);

        let resp_body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let create_json: serde_json::Value = serde_json::from_slice(&resp_body).unwrap();
        let job_id = create_json["id"].as_str().unwrap().to_string();

        let status = wait_for_job_terminal_status(&state, &job_id).await;
        let job = state.inner.jobs.get(&job_id).unwrap();
        assert_eq!(
            status,
            JobStatus::Failed,
            "expected Failed, got {:?}",
            job.status
        );
        assert_eq!(
            job.params
                .as_ref()
                .and_then(|params| params.get("greeting")),
            Some(&serde_json::json!("hello")),
            "job metadata should preserve submitted params"
        );
        assert!(
            !job.error
                .as_deref()
                .unwrap_or("")
                .contains("do not support workflow parameters"),
            "video workflow should no longer fail on params guard, got: {:?}",
            job.error,
        );
    }

    #[tokio::test]
    async fn test_update_config_invalid_json() {
        let mut app = test_router();

        let req = Request::builder()
            .method("PUT")
            .uri("/api/config")
            .header("content-type", "application/json")
            .body(Body::from(b"not valid json".to_vec()))
            .unwrap();

        let resp = send_request(&mut app, req).await;
        assert!(
            resp.status().is_client_error(),
            "expected client error, got {}",
            resp.status()
        );
    }

    /// The Settings form and the desktop language switch both PUT the whole
    /// document; without a version check the later write silently reverts
    /// the earlier one.
    #[tokio::test]
    async fn test_update_config_rejects_a_stale_if_match() {
        let state = test_state();
        let mut app = app_router(state.clone());

        let req = Request::builder()
            .uri("/api/config")
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let etag = resp
            .headers()
            .get(axum::http::header::ETAG)
            .expect("GET /api/config should carry an ETag")
            .to_str()
            .unwrap()
            .to_string();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let config: serde_json::Value = serde_json::from_slice(&body).unwrap();

        let put = |config: &serde_json::Value, if_match: Option<&str>| {
            let mut req = Request::builder()
                .method("PUT")
                .uri("/api/config")
                .header("content-type", "application/json");
            if let Some(if_match) = if_match {
                req = req.header(axum::http::header::IF_MATCH, if_match);
            }
            req.body(Body::from(serde_json::to_vec(config).unwrap()))
                .unwrap()
        };

        let mut language_switch = config.clone();
        language_switch["locale"] = serde_json::json!("zh-CN");
        let resp = send_request(&mut app, put(&language_switch, Some(&etag))).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let next_etag = resp
            .headers()
            .get(axum::http::header::ETAG)
            .expect("PUT /api/config should carry the new ETag")
            .to_str()
            .unwrap()
            .to_string();
        assert_ne!(next_etag, etag);

        let mut settings_form = config.clone();
        settings_form["paths"]["models_dir"] = serde_json::json!("models_custom");
        let resp = send_request(&mut app, put(&settings_form, Some(&etag))).await;
        assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["code"], "config_changed");
        assert_eq!(state.inner.config.read().await.locale, "zh-CN");
        assert_eq!(
            state.inner.config.read().await.paths.models_dir,
            PathBuf::from("models")
        );

        // Callers that do not send If-Match keep the old last-write-wins
        // behaviour.
        let resp = send_request(&mut app, put(&settings_form, None)).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_update_config_roundtrip() {
        let mut app = test_router();

        let req = Request::builder()
            .uri("/api/config")
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let mut config: serde_json::Value = serde_json::from_slice(&body).unwrap();

        let custom_models = temp_path_str("custom_models");
        config["paths"]["models_dir"] = serde_json::json!(custom_models);

        let req = Request::builder()
            .method("PUT")
            .uri("/api/config")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&config).unwrap()))
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let req = Request::builder()
            .uri("/api/config")
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let updated: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(updated["paths"]["models_dir"], custom_models);
    }

    #[tokio::test]
    async fn a_relative_workflows_dir_resolves_against_the_data_dir() {
        let workflows_rel = PathBuf::from(format!("my-workflows-{}", Uuid::new_v4()));
        let state = workflow_test_state(workflows_rel.clone());
        let data_dir = state.inner.data_dir.clone();
        let mut app = app_router(state);

        let body = serde_json::json!({
            "name": "Resolved Workflow",
            "description": "Tests current-dir resolution",
            "workflow": {"nodes": [], "connections": []}
        });

        let req = Request::builder()
            .method("POST")
            .uri("/api/workflows")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::CREATED);

        let expected_file = data_dir.join(&workflows_rel).join("Resolved Workflow.json");
        assert!(
            expected_file.exists(),
            "Workflow file should be at {}",
            expected_file.display()
        );
        assert!(
            !workflows_rel.exists(),
            "a relative workflows_dir must not follow the process working directory"
        );

        let _ = std::fs::remove_dir_all(data_dir.join(&workflows_rel));
        let _ = std::fs::remove_dir_all(&workflows_rel);
    }

    #[tokio::test]
    async fn test_get_memory_endpoints_are_replaced_by_performance_routes() {
        let mut app = test_router();

        for endpoint in [
            "/api/performance/current",
            "/api/performance/overview",
            "/api/performance/export",
            "/api/performance/capabilities",
        ] {
            let req = Request::builder()
                .uri(endpoint)
                .body(Body::empty())
                .unwrap();
            let resp = send_request(&mut app, req).await;
            assert_eq!(resp.status(), StatusCode::OK, "expected 200 for {endpoint}");

            let content_type = resp
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            assert!(
                content_type.contains("application/json"),
                "expected JSON content-type for {endpoint}, got {content_type}"
            );
        }

        for endpoint in [
            "/api/memory/current",
            "/api/memory/overview",
            "/api/memory/export",
            "/api/memory/capabilities",
        ] {
            let req = Request::builder()
                .uri(endpoint)
                .body(Body::empty())
                .unwrap();
            let resp = send_request(&mut app, req).await;
            assert_eq!(
                resp.status(),
                StatusCode::NOT_FOUND,
                "expected deterministic API 404 for {endpoint}"
            );
        }
    }

    #[tokio::test]
    async fn test_memory_endpoints_do_not_fallback_to_spa() {
        let static_dir = unique_temp_dir("videnoa-spa-memory-fallback");
        std::fs::create_dir_all(&static_dir).expect("create static dir");
        std::fs::write(
            static_dir.join("index.html"),
            "<html><body>SPA</body></html>",
        )
        .expect("write index.html");

        let state = test_state();
        let mut app = app_router_with_static(state, Some(&static_dir));

        let req = Request::builder()
            .uri("/api/memory/current")
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        let content_type = resp
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert!(
            !content_type.contains("text/html"),
            "legacy API route must not fall through to SPA HTML"
        );

        let _ = std::fs::remove_dir_all(&static_dir);
    }

    #[tokio::test]
    async fn test_performance_route_still_returns_json_with_spa_static_fallback_enabled() {
        let static_dir = unique_temp_dir("videnoa-spa-performance-route");
        std::fs::create_dir_all(&static_dir).expect("create static dir");
        std::fs::write(
            static_dir.join("index.html"),
            "<html><body>SPA</body></html>",
        )
        .expect("write index.html");

        let state = test_state();
        let mut app = app_router_with_static(state, Some(&static_dir));

        let req = Request::builder()
            .uri("/api/performance/current")
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let content_type = resp
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert!(
            content_type.contains("application/json"),
            "performance route must resolve to API JSON even when SPA fallback is enabled"
        );

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["status"], "disabled");
        assert_eq!(payload["enabled"], false);

        let req = Request::builder().uri("/").body(Body::empty()).unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let content_type = resp
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert!(
            content_type.contains("text/html"),
            "non-API route should still use SPA fallback"
        );

        let _ = std::fs::remove_dir_all(&static_dir);
    }

    #[tokio::test]
    async fn test_performance_routes_use_enabled_envelopes_when_profiling_is_enabled() {
        let state = test_state();
        {
            let mut config = state.inner.config.write().await;
            config.performance.profiling_enabled = true;
        }

        let mut app = app_router(state);

        for endpoint in [
            "/api/performance/current",
            "/api/performance/overview",
            "/api/performance/export",
            "/api/performance/capabilities",
        ] {
            let req = Request::builder()
                .uri(endpoint)
                .body(Body::empty())
                .unwrap();
            let resp = send_request(&mut app, req).await;
            assert_eq!(resp.status(), StatusCode::OK, "expected 200 for {endpoint}");

            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(
                payload["enabled"], true,
                "enabled flag mismatch for {endpoint}"
            );
            assert_ne!(
                payload["status"],
                serde_json::json!("disabled"),
                "status should not be disabled for {endpoint}",
            );
        }

        let req = Request::builder()
            .uri("/api/performance/overview")
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(payload["metrics"].is_object());
        // RAM metrics are read from /proc and are only reported on Linux.
        if cfg!(target_os = "linux") {
            assert!(payload["metrics"].get("ram_used_bytes").is_some());
            assert!(payload["metrics"].get("ram_total_bytes").is_some());
        }

        let req = Request::builder()
            .uri("/api/performance/export")
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(payload["series"].as_array().map(|rows| rows.len()), Some(2));
    }

    #[tokio::test]
    async fn test_performance_export_accumulates_time_series_samples_over_requests() {
        let state = test_state();
        {
            let mut config = state.inner.config.write().await;
            config.performance.profiling_enabled = true;
        }

        let mut app = app_router(state);

        for _ in 0..2 {
            let req = Request::builder()
                .uri("/api/performance/export")
                .body(Body::empty())
                .unwrap();
            let _ = send_request(&mut app, req).await;
            tokio::time::sleep(Duration::from_millis(2)).await;
        }

        let req = Request::builder()
            .uri("/api/performance/export")
            .body(Body::empty())
            .unwrap();
        let resp = send_request(&mut app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let series = payload["series"]
            .as_array()
            .expect("performance export should include a series array");
        assert_eq!(series.len(), 3);

        let ordered_timestamps = series
            .iter()
            .map(|entry| {
                entry["timestamp_ms"]
                    .as_i64()
                    .expect("series entry should include timestamp_ms")
            })
            .collect::<Vec<_>>();

        let mut sorted_unique_timestamps = ordered_timestamps.clone();
        sorted_unique_timestamps.sort_unstable();
        sorted_unique_timestamps.dedup();

        assert_eq!(sorted_unique_timestamps.len(), 3);
        assert_eq!(
            ordered_timestamps, sorted_unique_timestamps,
            "series entries should be ordered by timestamp",
        );
    }

    fn performance_contract_router(
        current_payload: serde_json::Value,
        overview_payload: serde_json::Value,
        export_payload: serde_json::Value,
        capabilities_payload: serde_json::Value,
    ) -> Router {
        Router::new()
            .route(
                "/api/performance/current",
                axum::routing::get(move || {
                    let payload = current_payload.clone();
                    async move { Json(payload) }
                }),
            )
            .route(
                "/api/performance/overview",
                axum::routing::get(move || {
                    let payload = overview_payload.clone();
                    async move { Json(payload) }
                }),
            )
            .route(
                "/api/performance/export",
                axum::routing::get(move || {
                    let payload = export_payload.clone();
                    async move { Json(payload) }
                }),
            )
            .route(
                "/api/performance/capabilities",
                axum::routing::get(move || {
                    let payload = capabilities_payload.clone();
                    async move { Json(payload) }
                }),
            )
    }

    async fn get_performance_contract_json(router: &mut Router, uri: &str) -> serde_json::Value {
        let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let resp = send_request(router, req).await;
        assert_eq!(resp.status(), StatusCode::OK, "unexpected status for {uri}");
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    #[tokio::test]
    async fn test_performance_contract_routes_use_deterministic_off_envelopes() {
        let mut app = performance_contract_router(
            serde_json::json!({
                "status": "disabled",
                "enabled": false,
                "reason": "disabled_by_config",
                "message": "telemetry disabled",
                "metrics": null,
            }),
            serde_json::json!({
                "status": "disabled",
                "enabled": false,
                "reason": "disabled_by_config",
                "message": "telemetry disabled",
                "metrics": null,
            }),
            serde_json::json!({
                "status": "disabled",
                "enabled": false,
                "reason": "disabled_by_config",
                "message": "telemetry disabled",
                "series": [],
            }),
            serde_json::json!({
                "status": "disabled",
                "enabled": false,
                "reason": "disabled_by_config",
                "message": "telemetry disabled",
                "supported_statuses": ["disabled", "enabled", "degraded", "partial"],
            }),
        );

        let current = get_performance_contract_json(&mut app, "/api/performance/current").await;
        let overview = get_performance_contract_json(&mut app, "/api/performance/overview").await;
        let exported = get_performance_contract_json(&mut app, "/api/performance/export").await;
        let capabilities =
            get_performance_contract_json(&mut app, "/api/performance/capabilities").await;

        for payload in [&current, &overview, &exported, &capabilities] {
            assert_eq!(payload["status"], "disabled");
            assert_eq!(payload["enabled"], false);
        }

        assert!(current["metrics"].is_null());
        assert!(overview["metrics"].is_null());
        assert_eq!(exported["series"], serde_json::json!([]));
        assert_eq!(
            capabilities["supported_statuses"],
            serde_json::json!(["disabled", "enabled", "degraded", "partial"]),
        );
    }

    #[tokio::test]
    async fn test_performance_contract_routes_keep_partial_enabled_with_sparse_metrics() {
        let mut app = performance_contract_router(
            serde_json::json!({
                "status": "partial",
                "enabled": true,
                "reason": "gpu_missing",
                "message": "partial telemetry",
                "metrics": {
                    "cpu_util_percent": 24.0,
                    "gpu_util_percent": null,
                },
            }),
            serde_json::json!({
                "status": "partial",
                "enabled": true,
                "reason": "gpu_missing",
                "message": "partial telemetry",
                "metrics": {
                    "cpu_util_percent": 24.0,
                    "ram_used_bytes": 2147483648u64,
                },
            }),
            serde_json::json!({
                "status": "partial",
                "enabled": true,
                "reason": "cpu_only",
                "message": "partial export",
                "series": [
                    {
                        "timestamp_ms": 1700000000000u64,
                        "metrics": {
                            "cpu_util_percent": 21.0,
                        },
                    },
                ],
            }),
            serde_json::json!({
                "status": "partial",
                "enabled": true,
                "reason": "cpu_only",
                "message": "partial capabilities",
                "supported_statuses": ["disabled", "enabled", "degraded", "partial"],
            }),
        );

        let current = get_performance_contract_json(&mut app, "/api/performance/current").await;
        let overview = get_performance_contract_json(&mut app, "/api/performance/overview").await;
        let exported = get_performance_contract_json(&mut app, "/api/performance/export").await;
        let capabilities =
            get_performance_contract_json(&mut app, "/api/performance/capabilities").await;

        for payload in [&current, &overview, &exported, &capabilities] {
            assert_eq!(payload["status"], "partial");
            assert_eq!(payload["enabled"], true);
        }

        assert_eq!(
            current["metrics"]["gpu_util_percent"],
            serde_json::Value::Null
        );
        assert!(overview["metrics"].get("gpu_util_percent").is_none());
        assert_eq!(
            exported["series"].as_array().map(|rows| rows.len()),
            Some(1)
        );
        assert_eq!(
            exported["series"][0]["metrics"]["cpu_util_percent"],
            serde_json::json!(21.0),
        );
        assert_eq!(capabilities["supported_statuses"][3], "partial");
    }

    #[tokio::test]
    async fn test_performance_contract_routes_keep_degraded_enabled_with_fallback_series() {
        let mut app = performance_contract_router(
            serde_json::json!({
                "status": "degraded",
                "enabled": true,
                "reason": "sampler_stale",
                "message": "degraded telemetry",
                "metrics": {
                    "cpu_util_percent": 12.0,
                    "gpu_util_percent": null,
                },
            }),
            serde_json::json!({
                "status": "degraded",
                "enabled": true,
                "reason": "sampler_stale",
                "message": "degraded telemetry",
                "metrics": {
                    "cpu_util_percent": 12.0,
                    "ram_used_bytes": 3221225472u64,
                    "ram_total_bytes": 8589934592u64,
                },
            }),
            serde_json::json!({
                "status": "degraded",
                "enabled": true,
                "reason": "export_missing_keys",
                "message": "degraded export",
                "series": [
                    {
                        "timestamp_ms": 1700000000000u64,
                        "metrics": {
                            "temperature_celsius": 61.0,
                        },
                    },
                    {
                        "timestamp_ms": 1700000001000u64,
                        "metrics": {
                            "temperature_celsius": 62.0,
                        },
                    },
                ],
            }),
            serde_json::json!({
                "status": "degraded",
                "enabled": true,
                "reason": "sampler_stale",
                "message": "degraded capabilities",
                "supported_statuses": ["disabled", "enabled", "degraded", "partial"],
            }),
        );

        let current = get_performance_contract_json(&mut app, "/api/performance/current").await;
        let overview = get_performance_contract_json(&mut app, "/api/performance/overview").await;
        let exported = get_performance_contract_json(&mut app, "/api/performance/export").await;
        let capabilities =
            get_performance_contract_json(&mut app, "/api/performance/capabilities").await;

        for payload in [&current, &overview, &exported, &capabilities] {
            assert_eq!(payload["status"], "degraded");
            assert_eq!(payload["enabled"], true);
        }

        assert_eq!(
            current["metrics"]["gpu_util_percent"],
            serde_json::Value::Null
        );
        assert_eq!(
            exported["series"].as_array().map(|rows| rows.len()),
            Some(2),
            "degraded export should keep deterministic fallback rows",
        );
        assert!(
            overview["metrics"].get("gpu_util_percent").is_none(),
            "degraded overview allows sparse/missing fields for deterministic fallback",
        );
        assert_eq!(capabilities["supported_statuses"][2], "degraded");
    }

    #[test]
    fn test_parse_proc_stat_cpu_line_extracts_total_and_idle_ticks() {
        let parsed = parse_proc_stat_cpu_line("cpu  100 20 30 400 50 0 10 0 0 0")
            .expect("cpu line should parse");
        assert_eq!(parsed.total_ticks, 610);
        assert_eq!(parsed.idle_ticks, 450);
    }

    #[test]
    fn test_compute_cpu_util_percent_uses_tick_deltas() {
        let previous = CpuTimes {
            total_ticks: 1_000,
            idle_ticks: 400,
        };
        let current = CpuTimes {
            total_ticks: 1_200,
            idle_ticks: 460,
        };

        let percent =
            compute_cpu_util_percent(previous, current).expect("deltas should produce percent");
        assert!((percent - 70.0).abs() < 1e-6);
    }

    /// A waiter dropped after the lock was handed to it, before it ran again,
    /// must not leave the key's entry behind.
    #[tokio::test]
    async fn cancelled_idempotency_key_waiter_does_not_leak_the_lock_entry() {
        let state = test_state();
        let holder = state.lock_idempotency_key("leak-key").await;
        let mut waiter = Box::pin(state.lock_idempotency_key("leak-key"));
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(std::future::Future::poll(waiter.as_mut(), &mut context).is_pending());
        // Hands the lock to the queued waiter, which is never polled again.
        drop(holder);
        drop(waiter);
        assert!(state.inner.idempotency_key_locks.is_empty());
    }

    /// A hung driver makes nvidia-smi hang; the query gives up instead.
    #[cfg(target_os = "linux")]
    #[test]
    fn nvidia_smi_query_gives_up_at_its_deadline() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        // Test-only stand-in for a hung nvidia-smi.
        let script = dir.path().join("hung-nvidia-smi");
        std::fs::write(&script, "#!/bin/sh\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let started = Instant::now();
        assert!(
            nvidia_smi_stdout(&mut Command::new(&script), Duration::from_millis(200)).is_none()
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn test_parse_nvidia_smi_gpu_rows_parses_multiple_rows_and_skips_na() {
        let stdout =
            "0, GPU-aaaa-1111, N/A, 512, 8192\n1, GPU-bbbb-2222, 45, 1024, 8192\n2, GPU-cccc-3333, 80, 4096, 24576\n";
        let rows = parse_nvidia_smi_gpu_rows(stdout);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].index, 1);
        assert_eq!(rows[0].uuid, "GPU-bbbb-2222");
        assert_eq!(rows[0].snapshot.gpu_util_percent, 45.0);
        assert_eq!(rows[0].snapshot.vram_used_bytes, 1024 * BYTES_PER_MIB);
        assert_eq!(rows[0].snapshot.vram_total_bytes, 8192 * BYTES_PER_MIB);
        assert_eq!(rows[1].index, 2);
        assert_eq!(rows[1].uuid, "GPU-cccc-3333");
    }

    #[test]
    fn test_select_nvidia_smi_gpu_metrics_matches_process_gpu_and_sums_vram() {
        let gpu_rows = parse_nvidia_smi_gpu_rows(
            "0, GPU-aaaa-1111, 5, 512, 8192\n1, GPU-bbbb-2222, 85, 4096, 24576\n",
        );
        let compute_apps = parse_nvidia_smi_compute_app_rows(
            "222, GPU-aaaa-1111, 64\n111, GPU-bbbb-2222, 32\n111, GPU-bbbb-2222, 128\n111, GPU-bbbb-2222, N/A\n",
        );

        let selected = select_nvidia_smi_gpu_metrics(&gpu_rows, &compute_apps, 111, Some("0,1"))
            .expect("matching process GPU row should be selected");
        assert_eq!(selected.snapshot.gpu_util_percent, 85.0);
        assert_eq!(selected.snapshot.vram_used_bytes, 4096 * BYTES_PER_MIB);
        assert_eq!(selected.snapshot.vram_total_bytes, 24576 * BYTES_PER_MIB);
        assert_eq!(
            selected.process_vram_used_bytes,
            Some((32 + 128) * BYTES_PER_MIB)
        );
    }

    #[test]
    fn test_select_nvidia_smi_gpu_metrics_matches_process_with_na_vram() {
        let gpu_rows = parse_nvidia_smi_gpu_rows(
            "0, GPU-aaaa-1111, 5, 512, 8192\n1, GPU-bbbb-2222, 72, 2048, 16384\n",
        );
        let compute_apps = parse_nvidia_smi_compute_app_rows("111, GPU-bbbb-2222, N/A\n");

        let selected = select_nvidia_smi_gpu_metrics(&gpu_rows, &compute_apps, 111, None)
            .expect("process GPU should still match when used_gpu_memory is N/A");
        assert_eq!(selected.snapshot.gpu_util_percent, 72.0);
        assert_eq!(selected.snapshot.vram_total_bytes, 16384 * BYTES_PER_MIB);
        assert_eq!(selected.process_vram_used_bytes, None);
    }

    #[test]
    fn test_select_nvidia_smi_gpu_metrics_prefers_highest_vram_when_pid_spans_gpus() {
        let gpu_rows = parse_nvidia_smi_gpu_rows(
            "0, GPU-aaaa-1111, 10, 1024, 8192\n1, GPU-bbbb-2222, 90, 8192, 24576\n",
        );
        let compute_apps =
            parse_nvidia_smi_compute_app_rows("111, GPU-aaaa-1111, 64\n111, GPU-bbbb-2222, 4096\n");

        let selected = select_nvidia_smi_gpu_metrics(&gpu_rows, &compute_apps, 111, None)
            .expect("should select GPU where this process uses more VRAM");
        assert_eq!(selected.snapshot.gpu_util_percent, 90.0);
        assert_eq!(selected.process_vram_used_bytes, Some(4096 * BYTES_PER_MIB));
    }

    #[test]
    fn test_select_nvidia_smi_gpu_metrics_falls_back_to_cuda_visible_devices_then_first() {
        let gpu_rows = parse_nvidia_smi_gpu_rows(
            "0, GPU-aaaa-1111, 5, 512, 8192\n1, GPU-bbbb-2222, 60, 2048, 24576\n",
        );

        let by_index = select_nvidia_smi_gpu_metrics(&gpu_rows, &[], 111, Some("1,0")).unwrap();
        assert_eq!(by_index.snapshot.gpu_util_percent, 60.0);
        assert_eq!(by_index.process_vram_used_bytes, None);

        let by_uuid =
            select_nvidia_smi_gpu_metrics(&gpu_rows, &[], 111, Some("GPU-bbbb-2222")).unwrap();
        assert_eq!(by_uuid.snapshot.gpu_util_percent, 60.0);

        let by_prefix =
            select_nvidia_smi_gpu_metrics(&gpu_rows, &[], 111, Some("GPU-bbbb")).unwrap();
        assert_eq!(by_prefix.snapshot.gpu_util_percent, 60.0);

        let unmatched = select_nvidia_smi_gpu_metrics(&gpu_rows, &[], 111, Some("99")).unwrap();
        assert_eq!(unmatched.snapshot.gpu_util_percent, 5.0);

        let default_first = select_nvidia_smi_gpu_metrics(&gpu_rows, &[], 111, None).unwrap();
        assert_eq!(default_first.snapshot.gpu_util_percent, 5.0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_query_nvidia_smi_gpu_metrics_with_selects_process_gpu_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-nvidia-smi.sh");
        std::fs::write(
            &script,
            r#"case "$1" in
  --query-gpu=index,uuid,utilization.gpu,memory.used,memory.total)
    printf '0, GPU-aaaa-1111, 5, 512, 8192\n1, GPU-bbbb-2222, 88, 6144, 24576\n'
    ;;
  --query-compute-apps=pid,gpu_uuid,used_gpu_memory)
    printf '99999, GPU-aaaa-1111, 256\n4242, GPU-bbbb-2222, 4096\n'
    ;;
  *)
    exit 1
    ;;
esac
"#,
        )
        .unwrap();

        let make_cmd = |args: &[&str]| {
            let mut cmd = Command::new("/bin/sh");
            cmd.arg(&script).args(args);
            cmd
        };

        let metrics = query_nvidia_smi_gpu_metrics_with(make_cmd, 4242, None)
            .expect("fake nvidia-smi should select GPU 1 for pid 4242");
        assert_eq!(metrics.snapshot.gpu_util_percent, 88.0);
        assert_eq!(metrics.snapshot.vram_used_bytes, 6144 * BYTES_PER_MIB);
        assert_eq!(metrics.snapshot.vram_total_bytes, 24576 * BYTES_PER_MIB);
        assert_eq!(metrics.process_vram_used_bytes, Some(4096 * BYTES_PER_MIB));

        let idle_with_env = query_nvidia_smi_gpu_metrics_with(make_cmd, 7777, Some("1"))
            .expect("idle pid should honor CUDA_VISIBLE_DEVICES=1");
        assert_eq!(idle_with_env.snapshot.gpu_util_percent, 88.0);
        assert_eq!(idle_with_env.process_vram_used_bytes, None);
    }

    #[test]
    fn test_enabled_performance_envelope_status_transitions_match_metric_coverage() {
        let empty_sample = RuntimePerformanceSample {
            metrics: serde_json::Map::new(),
            has_cpu_metrics: false,
            has_memory_metrics: false,
            has_gpu_metrics: false,
            has_vram_metrics: false,
        };
        assert_eq!(
            enabled_performance_envelope(&empty_sample)["status"],
            "degraded"
        );

        let partial_sample = RuntimePerformanceSample {
            metrics: serde_json::Map::new(),
            has_cpu_metrics: true,
            has_memory_metrics: true,
            has_gpu_metrics: false,
            has_vram_metrics: false,
        };
        assert_eq!(
            enabled_performance_envelope(&partial_sample)["status"],
            "partial"
        );

        let full_sample = RuntimePerformanceSample {
            metrics: serde_json::Map::new(),
            has_cpu_metrics: true,
            has_memory_metrics: true,
            has_gpu_metrics: true,
            has_vram_metrics: true,
        };
        assert_eq!(
            enabled_performance_envelope(&full_sample)["status"],
            "enabled"
        );
    }

    /// `POST /api/run` validates the saved workflow before the Controller's
    /// params are injected, so every bundled preset must pass that validation
    /// with its inputs fed only through `WorkflowInput` connections.
    #[test]
    fn bundled_presets_pass_run_validation_before_param_injection() {
        let presets_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../presets");
        let data_dir = unique_temp_dir("videnoa-preset-validation");
        let mut config = AppConfig::default();
        config.paths.presets_dir = presets_dir.clone();
        let state = app_state_with_config(config, data_dir.join("config.toml"), data_dir);
        let presets = load_builtin_presets(&presets_dir);

        let preset_files = std::fs::read_dir(&presets_dir)
            .expect("read presets dir")
            .flatten()
            .filter(|entry| entry.path().extension().and_then(|e| e.to_str()) == Some("json"))
            .count();
        assert!(
            preset_files > 0,
            "no presets found in {}",
            presets_dir.display()
        );
        assert_eq!(presets.len(), preset_files, "every preset should load");

        for preset in presets.iter() {
            if let Err(error) = parse_and_validate_workflow(&state, preset.workflow.clone()) {
                panic!("preset '{}' fails run validation: {error:?}", preset.key());
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn delete_during_terminal_commit_to_publish_window_preserves_completed_state() {
        let data_dir = test_data_dir();
        let state = test_state_with_data_dir(data_dir.clone());
        let (persisted_tx, persisted_rx) = std::sync::mpsc::sync_channel::<String>(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let release_rx = Arc::new(std::sync::Mutex::new(release_rx));

        *state
            .inner
            .after_terminal_persist_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(Arc::new(move |job_id: &str| {
            let _ = persisted_tx.send(job_id.to_owned());
            tokio::task::block_in_place(|| {
                let _ = release_rx
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .recv_timeout(Duration::from_secs(10));
            });
        }));

        let mut app = app_router(state.clone());
        let job_id = create_job_id(&mut app, delay_workflow_json(0)).await;

        let paused_id = tokio::task::spawn_blocking(move || {
            persisted_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("finish_job should reach after_terminal_persist_hook")
        })
        .await
        .unwrap();
        assert_eq!(paused_id, job_id);

        // SQLite has committed `completed`, while public in-memory status is still `running`.
        let conn = Connection::open(data_dir.join("jobs.db")).expect("open jobs db");
        let query_row = |conn: &Connection, id: &str| -> (String, Option<String>, Option<String>) {
            conn.query_row(
                "SELECT status, cancel_reason, cancel_requested_at FROM jobs WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("job row should exist")
        };
        assert_eq!(
            query_row(&conn, &job_id),
            ("completed".to_owned(), None, None)
        );
        let (_, before_publish) = get_job_json(&mut app, &job_id).await;
        assert_eq!(before_publish["status"], "running", "{before_publish}");

        // Concurrent DELETE arriving in this window must NOT revert SQLite to `running`
        // or pollute `cancel_request` in either SQLite or memory.
        assert_eq!(delete_job(&mut app, &job_id).await, StatusCode::NO_CONTENT);
        assert_eq!(
            query_row(&conn, &job_id),
            ("completed".to_owned(), None, None),
            "DELETE must never clobber a persisted completed row back to running"
        );

        // Clear the hook and let `finish_job` publish the terminal transition.
        *state
            .inner
            .after_terminal_persist_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        release_tx.send(()).unwrap();

        assert_eq!(
            wait_for_job_terminal_status(&state, &job_id).await,
            JobStatus::Completed
        );
        let (_, after_publish) = get_job_json(&mut app, &job_id).await;
        assert_eq!(after_publish["status"], "completed", "{after_publish}");
        assert!(
            after_publish.get("cancel_requested").is_none(),
            "{after_publish}"
        );
        assert!(
            after_publish.get("cancel_reason").is_none(),
            "{after_publish}"
        );
        assert!(after_publish["error"].is_null(), "{after_publish}");
        assert_eq!(
            query_row(&conn, &job_id),
            ("completed".to_owned(), None, None)
        );
        {
            let in_mem = state.inner.jobs.get(&job_id).expect("job in memory");
            assert_eq!(in_mem.status, JobStatus::Completed);
            assert!(in_mem.cancel_request.is_none());
            assert!(!in_mem.cancel_token.is_cancelled());
        }

        // Restart `AppState` on the same `data_dir` and verify `Completed` survives intact.
        drop(conn);
        let weak = Arc::downgrade(&state.inner);
        drop(app);
        drop(state);
        tokio::time::timeout(WAIT_BUDGET, async {
            while weak.strong_count() > 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("previous state references should drop");
        let lock_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(data_dir.join("instance.lock"))
            .unwrap();
        tokio::time::timeout(WAIT_BUDGET, async {
            while lock_file.try_lock().is_err() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("instance.lock should release");
        // Unlock before closing: a child forked meanwhile would keep it held.
        lock_file.unlock().unwrap();
        drop(lock_file);

        let restarted = test_state_with_data_dir(data_dir.clone());
        restarted.ensure_jobs_ready().unwrap();
        let mut restarted_app = app_router(restarted);
        let (http_status, restored) = get_job_json(&mut restarted_app, &job_id).await;
        assert_eq!(http_status, StatusCode::OK);
        assert_eq!(restored["status"], "completed", "{restored}");
        assert!(restored.get("cancel_requested").is_none(), "{restored}");

        // Deleting the finished job now removes its history row cleanly.
        assert_eq!(
            delete_job(&mut restarted_app, &job_id).await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            get_job_json(&mut restarted_app, &job_id).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(persisted_job_status(&data_dir, &job_id), None);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn shutdown_during_terminal_commit_to_publish_window_preserves_completed_state() {
        let data_dir = test_data_dir();
        let state = test_state_with_data_dir(data_dir.clone());
        let (persisted_tx, persisted_rx) = std::sync::mpsc::sync_channel::<String>(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let release_rx = Arc::new(std::sync::Mutex::new(release_rx));

        *state
            .inner
            .after_terminal_persist_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(Arc::new(move |job_id: &str| {
            let _ = persisted_tx.send(job_id.to_owned());
            tokio::task::block_in_place(|| {
                let _ = release_rx
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .recv_timeout(Duration::from_secs(10));
            });
        }));

        let mut app = app_router(state.clone());
        let job_id = create_job_id(&mut app, delay_workflow_json(0)).await;
        tokio::task::spawn_blocking(move || {
            persisted_rx.recv_timeout(Duration::from_secs(10)).unwrap()
        })
        .await
        .unwrap();

        state.begin_shutdown();

        *state
            .inner
            .after_terminal_persist_hook
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        release_tx.send(()).unwrap();

        assert!(state
            .wait_for_jobs_to_stop(Duration::from_secs(5))
            .await
            .is_empty());
        let (_, job_json) = get_job_json(&mut app, &job_id).await;
        assert_eq!(job_json["status"], "completed", "{job_json}");
        assert!(job_json.get("cancel_requested").is_none(), "{job_json}");
        assert_eq!(
            persisted_job_status(&data_dir, &job_id).as_deref(),
            Some("completed")
        );
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    struct CountingNode {
        executions: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl crate::node::Node for CountingNode {
        fn node_type(&self) -> &str {
            "test_count"
        }
        fn input_ports(&self) -> Vec<crate::node::PortDefinition> {
            vec![]
        }
        fn output_ports(&self) -> Vec<crate::node::PortDefinition> {
            vec![]
        }
        fn execute(
            &mut self,
            _inputs: &std::collections::HashMap<String, crate::types::PortData>,
            _ctx: &crate::node::ExecutionContext,
        ) -> Result<std::collections::HashMap<String, crate::types::PortData>> {
            self.executions
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(std::collections::HashMap::new())
        }
    }

    fn counting_test_state(
        data_dir: PathBuf,
        workflows_dir: PathBuf,
    ) -> (AppState, Arc<std::sync::atomic::AtomicUsize>) {
        let executions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let executions_for_node = Arc::clone(&executions);
        let mut node_registry = NodeRegistry::new();
        node_registry.register("test_count", move |_params| {
            Ok(Box::new(CountingNode {
                executions: Arc::clone(&executions_for_node),
            }))
        });
        let config = AppConfig {
            paths: crate::config::PathsConfig {
                models_dir: test_models_dir(),
                trt_cache_dir: temp_path("trt_cache"),
                presets_dir: temp_path("videnoa-test-presets-nonexistent"),
                workflows_dir,
            },
            ..AppConfig::default()
        };
        let state = AppState::new(
            node_registry,
            ModelRegistry::with_builtin_models(test_models_dir()),
            DashMap::new(),
            config,
            test_config_path(),
            data_dir,
        );
        (state, executions)
    }

    struct StalledStore {
        release_tx: Option<std::sync::mpsc::SyncSender<()>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl StalledStore {
        fn acquire(store: JobsPersistence) -> Self {
            let (locked_tx, locked_rx) = std::sync::mpsc::sync_channel(1);
            let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
            let thread = std::thread::spawn(move || {
                let _guard = store.lock_connection();
                let _ = locked_tx.send(());
                let _ = release_rx.recv();
            });
            locked_rx.recv().expect("store connection locked on thread");
            Self {
                release_tx: Some(release_tx),
                thread: Some(thread),
            }
        }

        fn release(mut self) {
            if let Some(tx) = self.release_tx.take() {
                let _ = tx.send(());
            }
            if let Some(handle) = self.thread.take() {
                handle.join().expect("stall thread exited cleanly");
            }
        }
    }

    impl Drop for StalledStore {
        fn drop(&mut self) {
            if let Some(tx) = self.release_tx.take() {
                let _ = tx.send(());
            }
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn shutdown_rejects_in_flight_submissions_after_db_lock_releases() {
        // Variant 1: `wait_for_jobs_to_stop` runs while SQLite is still locked,
        // then SQLite unlocks afterwards (exact sequence from review #2).
        let data_dir = test_data_dir();
        let workflows_dir = unique_temp_dir("videnoa-shutdown-inflight-wf");
        std::fs::create_dir_all(&workflows_dir).unwrap();
        let workflow = serde_json::json!({
            "nodes": [{"id": "count", "node_type": "test_count", "params": {}}],
            "connections": []
        });
        let (state, executions) = counting_test_state(data_dir.clone(), workflows_dir.clone());
        let app = app_router(state.clone());

        let store = state.job_store().unwrap().clone();
        let stall = StalledStore::acquire(store);

        let app_post = app.clone();
        let wf_post = workflow.clone();
        let post_handle = tokio::spawn(async move {
            let req = Request::builder()
                .method("POST")
                .uri("/api/jobs")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({ "workflow": wf_post }).to_string(),
                ))
                .unwrap();
            let resp = app_post.oneshot(req).await.unwrap();
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            (status, json)
        });

        tokio::time::timeout(WAIT_BUDGET, async {
            while state.in_flight_admissions() != 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("POST /api/jobs should pass admission and block on SQLite");

        state.begin_shutdown();
        let wait_started = Instant::now();
        let grace = Duration::from_millis(60);
        let remaining = state.wait_for_jobs_to_stop(grace).await;
        assert!(
            wait_started.elapsed() >= Duration::from_millis(50),
            "wait_for_jobs_to_stop must not return immediately while an admitted submission is in flight"
        );
        assert!(remaining.is_empty());

        stall.release();
        let (post_status, post_body) = post_handle.await.unwrap();
        assert_eq!(post_status, StatusCode::SERVICE_UNAVAILABLE, "{post_body}");
        assert_eq!(post_body["code"], "shutting_down", "{post_body}");
        assert_eq!(state.in_flight_admissions(), 0);
        assert!(state.inner.jobs.is_empty());
        assert_eq!(
            executions.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no uncancelled workflow node may run after shutdown"
        );
        let conn = Connection::open(data_dir.join("jobs.db")).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM jobs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0, "rolled-back submission must leave zero DB rows");
        drop(conn);
        drop(app);
        drop(state);
        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&workflows_dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 6)]
    async fn wait_for_jobs_to_stop_drains_in_flight_single_idempotent_and_batch_submissions() {
        let data_dir = test_data_dir();
        let workflows_dir = unique_temp_dir("videnoa-shutdown-drain-wf");
        std::fs::create_dir_all(&workflows_dir).unwrap();
        let workflow = serde_json::json!({
            "nodes": [{"id": "count", "node_type": "test_count", "params": {}}],
            "connections": []
        });
        write_json_file(
            &workflows_dir.join("saved-count.json"),
            &serde_json::json!({
                "name": "saved-count",
                "description": "",
                "workflow": workflow
            }),
        );

        let (state, executions) = counting_test_state(data_dir.clone(), workflows_dir.clone());
        let app = app_router(state.clone());

        let store = state.job_store().unwrap().clone();
        let stall = StalledStore::acquire(store);

        // 1. POST /api/jobs (1 slot)
        let app_jobs = app.clone();
        let wf_jobs = workflow.clone();
        let jobs_task = tokio::spawn(async move {
            let req = Request::builder()
                .method("POST")
                .uri("/api/jobs")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({ "workflow": wf_jobs }).to_string(),
                ))
                .unwrap();
            app_jobs.oneshot(req).await.unwrap().status()
        });

        // 2. POST /api/run (1 slot)
        let app_run = app.clone();
        let run_task = tokio::spawn(async move {
            let req = Request::builder()
                .method("POST")
                .uri("/api/run")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"workflow_name":"saved-count"}"#))
                .unwrap();
            app_run.oneshot(req).await.unwrap().status()
        });

        // 3. POST /api/batch with 2 files (2 slots)
        let app_batch = app.clone();
        let wf_batch = workflow.clone();
        let batch_task = tokio::spawn(async move {
            let req = Request::builder()
                .method("POST")
                .uri("/api/batch")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "file_paths": ["/tmp/a.mkv", "/tmp/b.mkv"],
                        "workflow": wf_batch
                    })
                    .to_string(),
                ))
                .unwrap();
            app_batch.oneshot(req).await.unwrap().status()
        });

        tokio::time::timeout(WAIT_BUDGET, async {
            while state.in_flight_admissions() != 4 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("all 4 admitted slots should be in flight while SQLite is stalled");

        state.begin_shutdown();
        let state_wait = state.clone();
        let wait_task = tokio::spawn(async move {
            state_wait
                .wait_for_jobs_to_stop(Duration::from_secs(5))
                .await
        });

        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !wait_task.is_finished(),
            "wait_for_jobs_to_stop must stay parked while admitted submissions are still draining"
        );

        stall.release();

        let left = tokio::time::timeout(WAIT_BUDGET, wait_task)
            .await
            .expect("wait_for_jobs_to_stop should complete once SQLite unblocks")
            .unwrap();
        assert!(left.is_empty());
        assert_eq!(jobs_task.await.unwrap(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(run_task.await.unwrap(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(batch_task.await.unwrap(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(state.in_flight_admissions(), 0);
        assert!(state.inner.jobs.is_empty());
        assert_eq!(executions.load(std::sync::atomic::Ordering::SeqCst), 0);

        let conn = Connection::open(data_dir.join("jobs.db")).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM jobs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
        drop(conn);
        drop(app);
        drop(state);
        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&workflows_dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn shutdown_rolls_back_in_flight_idempotent_claim_without_leaving_key_receipt() {
        let data_dir = test_data_dir();
        let workflows_dir = unique_temp_dir("videnoa-shutdown-idempotent-wf");
        std::fs::create_dir_all(&workflows_dir).unwrap();
        let workflow = serde_json::json!({
            "nodes": [{"id": "count", "node_type": "test_count", "params": {}}],
            "connections": []
        });
        let parsed_workflow: PipelineGraph = serde_json::from_value(workflow).unwrap();
        let (state, executions) = counting_test_state(data_dir.clone(), workflows_dir.clone());

        let store = state.job_store().unwrap().clone();
        let stall = StalledStore::acquire(store.clone());

        let state_claim = state.clone();
        let runtime_handle = tokio::runtime::Handle::current();
        let claim_task = tokio::task::spawn_blocking(move || {
            let key = IdempotencyKey::parse("inflight-shutdown-key").unwrap();
            let fp = RequestFingerprint::for_run("saved-count", None).unwrap();
            runtime_handle.block_on(create_idempotent_job(
                &state_claim,
                JobSubmission {
                    workflow: parsed_workflow,
                    params: None,
                    workflow_name: "saved-count".to_owned(),
                    workflow_source: WORKFLOW_SOURCE_API_RUN_WORKFLOWS.to_owned(),
                    rerun_of_job_id: None,
                },
                &key,
                &fp,
            ))
        });

        tokio::time::timeout(WAIT_BUDGET, async {
            while state.in_flight_admissions() != 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("idempotent submission should hold 1 in-flight slot while blocked on SQLite");

        state.begin_shutdown();
        let state_wait = state.clone();
        let wait_task = tokio::spawn(async move {
            state_wait
                .wait_for_jobs_to_stop(Duration::from_secs(5))
                .await
        });

        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!wait_task.is_finished());

        stall.release();

        assert!(wait_task.await.unwrap().is_empty());
        let claim_resp = claim_task
            .await
            .unwrap()
            .expect_err("in-flight idempotent claim should reject with 503 after shutdown")
            .into_response();
        assert_eq!(claim_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(state.in_flight_admissions(), 0);
        assert!(state.inner.jobs.is_empty());
        assert_eq!(executions.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(store
            .idempotent_job("inflight-shutdown-key")
            .unwrap()
            .is_none());

        drop(state);
        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&workflows_dir);
    }

    #[cfg(unix)]
    #[test]
    fn test_parse_proc_status_umask_handles_valid_and_missing_lines() {
        assert_eq!(
            parse_proc_status_umask("Name:\tvidenoa\nUmask:\t0022\nState:\tR (running)\n"),
            Some(0o022)
        );
        assert_eq!(parse_proc_status_umask("Umask:\t0077\n"), Some(0o077));
        assert_eq!(parse_proc_status_umask("Umask:\t0002\n"), Some(0o002));
        assert_eq!(parse_proc_status_umask("Name:\tvidenoa\n"), None);
        assert_eq!(parse_proc_status_umask("Umask:\tnot-octal\n"), None);
    }

    #[tokio::test]
    async fn idempotent_claim_window_hides_uncommitted_receipt_and_rolls_back_cleanly_on_shutdown()
    {
        let data_dir = test_data_dir();
        let workflows_dir = test_data_dir();
        std::fs::create_dir_all(&workflows_dir).unwrap();
        let workflow = serde_json::json!({
            "nodes": [{"id": "count", "node_type": "test_count", "params": {}}],
            "connections": []
        });
        std::fs::write(
            workflows_dir.join("saved-count.json"),
            serde_json::to_vec(&workflow).unwrap(),
        )
        .unwrap();
        let parsed_workflow: PipelineGraph = serde_json::from_value(workflow).unwrap();
        let (state, executions) = counting_test_state(data_dir.clone(), workflows_dir.clone());
        let mut app = app_router(state.clone());

        let (claimed_tx, claimed_rx) = tokio::sync::oneshot::channel::<String>();
        let claimed_tx = Arc::new(std::sync::Mutex::new(Some(claimed_tx)));
        let release = Arc::new(std::sync::Barrier::new(2));
        let release_hook = Arc::clone(&release);
        *state.inner.after_job_claim_hook.lock().unwrap() = Some(Arc::new(move |job_id| {
            if let Some(tx) = claimed_tx.lock().unwrap().take() {
                let _ = tx.send(job_id.to_owned());
            }
            release_hook.wait();
        }));

        let state_claim = state.clone();
        let handle = tokio::runtime::Handle::current();
        let claim_task = tokio::task::spawn_blocking(move || {
            let key = IdempotencyKey::parse("window-shutdown-key").unwrap();
            let fp = RequestFingerprint::for_run("saved-count", None).unwrap();
            handle.block_on(create_idempotent_job(
                &state_claim,
                JobSubmission {
                    workflow: parsed_workflow,
                    params: None,
                    workflow_name: "saved-count".to_owned(),
                    workflow_source: WORKFLOW_SOURCE_API_RUN_WORKFLOWS.to_owned(),
                    rerun_of_job_id: None,
                },
                &key,
                &fp,
            ))
        });

        let claimed_id = tokio::time::timeout(WAIT_BUDGET, claimed_rx)
            .await
            .expect("idempotent claim should reach post-SQLite barrier")
            .unwrap();

        // While the job is between SQLite claim and runtime queue acceptance,
        // ID lookup hides the uncommitted job immediately and key lookup blocks
        // behind the per-key lock rather than publishing a premature 200 receipt
        // or a premature 404 before the commit/rollback decision completes.
        assert_eq!(
            get_job_json(&mut app, &claimed_id).await.0,
            StatusCode::NOT_FOUND
        );
        let lookup_app = app.clone();
        let key_lookup_task = tokio::spawn(async move {
            lookup_app
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri("/api/jobs/by-idempotency-key/window-shutdown-key")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !key_lookup_task.is_finished(),
            "key lookup must wait for the in-flight claim to commit or roll back"
        );

        // Shutting down during this window rolls back the uncommitted claim with 503.
        state.begin_shutdown();
        let release_bg = tokio::task::spawn_blocking(move || {
            release.wait();
        });
        release_bg.await.unwrap();

        let claim_resp = claim_task
            .await
            .unwrap()
            .expect_err("uncommitted claim must fail with 503 when shutdown intervenes")
            .into_response();
        assert_eq!(claim_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let key_lookup = tokio::time::timeout(WAIT_BUDGET, key_lookup_task)
            .await
            .expect("key lookup should finish after rollback")
            .unwrap();
        assert_eq!(key_lookup.status(), StatusCode::NOT_FOUND);
        assert_eq!(executions.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(state
            .job_store()
            .unwrap()
            .idempotent_job("window-shutdown-key")
            .unwrap()
            .is_none());

        drop(state);
        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&workflows_dir);
    }

    #[tokio::test]
    async fn delete_during_idempotent_claim_window_returns_404_and_preserves_idempotency_record() {
        let data_dir = test_data_dir();
        let workflows_dir = test_data_dir();
        std::fs::create_dir_all(&workflows_dir).unwrap();
        let workflow = serde_json::json!({
            "nodes": [{"id": "count", "node_type": "test_count", "params": {}}],
            "connections": []
        });
        std::fs::write(
            workflows_dir.join("saved-count.json"),
            serde_json::to_vec(&workflow).unwrap(),
        )
        .unwrap();
        let parsed_workflow: PipelineGraph = serde_json::from_value(workflow).unwrap();
        let (state, _executions) = counting_test_state(data_dir.clone(), workflows_dir.clone());
        let mut app = app_router(state.clone());

        let (claimed_tx, claimed_rx) = tokio::sync::oneshot::channel::<String>();
        let claimed_tx = Arc::new(std::sync::Mutex::new(Some(claimed_tx)));
        let release = Arc::new(std::sync::Barrier::new(2));
        let release_hook = Arc::clone(&release);
        *state.inner.after_job_claim_hook.lock().unwrap() = Some(Arc::new(move |job_id| {
            if let Some(tx) = claimed_tx.lock().unwrap().take() {
                let _ = tx.send(job_id.to_owned());
            }
            release_hook.wait();
        }));

        let state_claim = state.clone();
        let handle = tokio::runtime::Handle::current();
        let claim_task = tokio::task::spawn_blocking(move || {
            let key = IdempotencyKey::parse("window-delete-key").unwrap();
            let fp = RequestFingerprint::for_run("saved-count", None).unwrap();
            handle.block_on(create_idempotent_job(
                &state_claim,
                JobSubmission {
                    workflow: parsed_workflow,
                    params: None,
                    workflow_name: "saved-count".to_owned(),
                    workflow_source: WORKFLOW_SOURCE_API_RUN_WORKFLOWS.to_owned(),
                    rerun_of_job_id: None,
                },
                &key,
                &fp,
            ))
        });

        let claimed_id = tokio::time::timeout(WAIT_BUDGET, claimed_rx)
            .await
            .expect("idempotent claim should reach post-SQLite barrier")
            .unwrap();

        // Attempting DELETE /api/jobs/{id} before formal queue acceptance must
        // return 404 rather than deleting the in-flight persisted row as "unloadable".
        assert_eq!(
            delete_job(&mut app, &claimed_id).await,
            StatusCode::NOT_FOUND
        );

        let release_bg = tokio::task::spawn_blocking(move || {
            release.wait();
        });
        release_bg.await.unwrap();

        let (status, Json(created)) = claim_task
            .await
            .unwrap()
            .expect("original creation should succeed cleanly");
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(created.id, claimed_id);

        // Durable idempotency receipt and runtime job must both exist and agree.
        let key_lookup = app
            .call(
                Request::builder()
                    .method("GET")
                    .uri("/api/jobs/by-idempotency-key/window-delete-key")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(key_lookup.status(), StatusCode::OK);
        assert_eq!(get_job_json(&mut app, &claimed_id).await.0, StatusCode::OK);
        assert_eq!(
            state
                .job_store()
                .unwrap()
                .idempotent_job("window-delete-key")
                .unwrap()
                .map(|r| r.id),
            Some(claimed_id)
        );

        drop(state);
        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&workflows_dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_save_workflow_overwrite_preserves_existing_file_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = unique_temp_dir("videnoa-wf-preserve-perms");
        let mut app = app_router(workflow_test_state(dir.clone()));

        for (name, target_mode) in [
            ("Private", 0o600_u32),
            ("GroupRead", 0o640_u32),
            ("WorldRead", 0o644_u32),
        ] {
            let create_body = serde_json::json!({
                "name": name,
                "description": "initial",
                "workflow": {"nodes": [], "connections": []}
            });
            let (status, _) = post_workflow(&mut app, create_body).await;
            assert_eq!(status, StatusCode::CREATED);

            let path = dir.join(format!("{name}.json"));
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(target_mode)).unwrap();
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                target_mode
            );

            let link = dir.join(format!("{name}.old.link"));
            std::fs::hard_link(&path, &link).unwrap();

            let overwrite_body = serde_json::json!({
                "name": name,
                "description": "updated",
                "workflow": {"nodes": [], "connections": []},
                "overwrite": true
            });
            let (status, _) = post_workflow(&mut app, overwrite_body).await;
            assert_eq!(status, StatusCode::CREATED);

            let actual_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(
                actual_mode, target_mode,
                "overwriting {name}.json must preserve mode {target_mode:04o}, got {actual_mode:04o}"
            );
            assert_eq!(saved_description(&path), "updated");
            assert_eq!(saved_description(&link), "initial");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn test_replace_workflow_file_preserves_0600_under_umask_022_subprocess() {
        use std::os::unix::fs::PermissionsExt;

        const CHILD_ENV: &str = "VIDENOA_TEST_UMASK_022_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            let dir = unique_temp_dir("videnoa-wf-umask022-child");
            std::fs::create_dir_all(&dir).unwrap();
            let target = dir.join("secret.json");
            std::fs::write(&target, br#"{"name":"secret","v":1}"#).unwrap();
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();

            replace_workflow_file(&target, br#"{"name":"secret","v":2}"#).unwrap();
            let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(
                mode, 0o600,
                "0600 workflow file must stay 0600 under umask 022, got {mode:04o}"
            );

            // Also verify creating a new file via replace_workflow_file under umask 022
            // respects the process umask (0644 on Linux) without calling libc::umask.
            let fresh = dir.join("fresh.json");
            replace_workflow_file(&fresh, br#"{"name":"fresh"}"#).unwrap();
            let fresh_mode = std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777;
            if cfg!(target_os = "linux") {
                assert_eq!(fresh_mode, 0o644, "got {fresh_mode:04o}");
            } else {
                assert_eq!(fresh_mode, 0o600, "got {fresh_mode:04o}");
            }

            let _ = std::fs::remove_dir_all(&dir);
            return;
        }

        let exe = std::env::current_exe().expect("current test binary path");
        let output = Command::new("sh")
            .arg("-c")
            .arg("umask 022 && exec \"$1\" --exact server::tests::test_replace_workflow_file_preserves_0600_under_umask_022_subprocess --nocapture")
            .arg("sh")
            .arg(&exe)
            .env(CHILD_ENV, "1")
            .output()
            .expect("spawn sh child with umask 022");
        assert!(
            output.status.success(),
            "umask 022 child failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
