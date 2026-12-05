use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::sync::broadcast;
use tokio::task::JoinSet;
use tokio::time::{interval_at, Instant, Interval, MissedTickBehavior};

use crate::domain::{WorkerCapabilities, WorkerId};
use crate::operations::EventHub;
use crate::persistence::{Store, WorkerHealthUpdate, WorkerRecord};
use crate::recovery::ShutdownCoordinator;
use crate::remote::{CapabilityCache, PayloadLimits, SystemClock};
use crate::scheduler::RuntimeSettings;

use super::{WorkerRegistry, WorkerRegistryError, WorkerRegistryErrorCode};
use probe::{probe, ProbeFailure, ProbeOutcome};

mod probe;

const MAX_CONCURRENT_PROBES: usize = 8;

/// The last error of a worker that rejected the saved credentials.
pub(crate) const AUTHENTICATION_FAILED: &str =
    "worker authentication failed; check the saved worker password";

#[derive(Debug, thiserror::Error)]
pub enum WorkerHealthError {
    #[error(transparent)]
    Persistence(#[from] crate::persistence::PersistenceError),
    #[error("worker health probe task terminated unexpectedly")]
    ProbeJoin(#[from] tokio::task::JoinError),
    #[error("worker health deadline cannot be represented")]
    DeadlineRange,
    #[error("worker health persistence failed")]
    Registry(#[from] WorkerRegistryError),
}

pub struct WorkerHealthService {
    store: Store,
    registry: WorkerRegistry,
    runtime_settings: RuntimeSettings,
    payload_limits: PayloadLimits,
    shutdown: ShutdownCoordinator,
    wakeups: broadcast::Receiver<()>,
    authentication_blocks: HashMap<WorkerId, u64>,
}

impl WorkerHealthService {
    #[must_use]
    pub fn new(
        store: Store,
        runtime_settings: RuntimeSettings,
        payload_limits: PayloadLimits,
        shutdown: ShutdownCoordinator,
        events: &EventHub,
    ) -> Self {
        Self {
            registry: WorkerRegistry::new(store.clone()),
            store,
            runtime_settings,
            payload_limits,
            shutdown,
            wakeups: events.subscribe_wakeups(),
            authentication_blocks: HashMap::new(),
        }
    }

    /// Refreshes enabled workers until coordinated shutdown closes stage intake.
    ///
    /// # Errors
    /// Returns when worker persistence fails or a probe task terminates unexpectedly.
    pub async fn run(mut self) -> Result<(), WorkerHealthError> {
        let cancellation = self.shutdown.cancellation_token();
        let mut cadence = self.health_cadence();
        let mut cache = CapabilityCache::new(SystemClock::new(), cadence);
        let mut poll = ticker(cadence);

        loop {
            // The cadence is a live setting: follow it, and keep the catalog
            // lifetime equal to it.
            let live = self.health_cadence();
            if live != cadence {
                cadence = live;
                cache = CapabilityCache::new(SystemClock::new(), cadence);
                poll = ticker(cadence);
            }
            self.refresh_due(&mut cache).await?;
            tokio::select! {
                () = cancellation.cancelled() => return Ok(()),
                received = self.wakeups.recv() => {
                    if matches!(received, Err(broadcast::error::RecvError::Closed)) {
                        return Ok(());
                    }
                }
                _ = poll.tick() => {}
            }
        }
    }

    async fn refresh_due(
        &mut self,
        cache: &mut CapabilityCache<SystemClock>,
    ) -> Result<(), WorkerHealthError> {
        let now = Utc::now();
        let workers = self.store.workers().await?;
        self.authentication_blocks
            .retain(|id, _| workers.iter().any(|worker| worker.id == *id));
        let mut pending: VecDeque<_> = workers
            .into_iter()
            .filter(|worker| match self.authentication_blocks.get(&worker.id) {
                Some(version) => worker.enabled && *version != worker.version,
                None => due(worker, now),
            })
            .collect();
        let mut probes = JoinSet::new();
        while !pending.is_empty() || !probes.is_empty() {
            while probes.len() < MAX_CONCURRENT_PROBES {
                let Some(worker) = pending.pop_front() else {
                    break;
                };
                let Some(stage) = self.shutdown.begin_stage() else {
                    pending.clear();
                    break;
                };
                if !worker.online {
                    cache.invalidate(
                        &worker.api_url,
                        crate::remote::CacheInvalidation::RemoteError,
                    );
                }
                let cached = cache.catalog(&worker.api_url);
                let settings = self.runtime_settings.clone();
                let limits = self.payload_limits;
                probes.spawn(probe(worker, cached, settings, limits, stage));
            }
            let Some(joined) = probes.join_next().await else {
                break;
            };
            let outcome = joined?;
            self.persist(outcome, cache, Utc::now()).await?;
        }
        Ok(())
    }

    async fn persist(
        &mut self,
        outcome: ProbeOutcome,
        cache: &mut CapabilityCache<SystemClock>,
        now: DateTime<Utc>,
    ) -> Result<(), WorkerHealthError> {
        let authentication_failed = matches!(
            &outcome,
            ProbeOutcome::Failed {
                failure: ProbeFailure::Authentication,
                ..
            }
        );
        let was_online = match &outcome {
            ProbeOutcome::Healthy { worker, .. } | ProbeOutcome::Failed { worker, .. } => {
                worker.online
            }
        };
        // The probe's own stage ended with it; once shutdown has begun, its
        // result is dropped rather than written.
        let Some(stage) = self.shutdown.begin_stage() else {
            return Ok(());
        };
        let (update, catalog) = match outcome {
            ProbeOutcome::Healthy {
                worker,
                catalog,
                fetched,
            } => (
                WorkerHealthUpdate {
                    id: worker.id,
                    expected_version: worker.version,
                    online: true,
                    // A cached catalog is the one already stored, with the
                    // time it was really fetched.
                    capabilities: if fetched {
                        WorkerCapabilities {
                            workflows: catalog.eligible_workflows(),
                            invalid_workflows: catalog.invalid_workflows(),
                            refreshed_at: Some(now),
                        }
                    } else {
                        worker.capabilities.clone()
                    },
                    last_seen_at: Some(now),
                    health_retry_count: 0,
                    next_health_check_at: Some(deadline(now, self.health_cadence())?),
                    last_error: None,
                    updated_at: now,
                },
                // Re-inserting a cached catalog would renew its lifetime, so
                // it would never be fetched again.
                fetched.then_some(catalog),
            ),
            ProbeOutcome::Failed { worker, failure } => {
                cache.invalidate(&worker.api_url, failure.invalidation());
                let (retry_count, delay) = retry(&worker, &self.runtime_settings);
                (
                    WorkerHealthUpdate {
                        id: worker.id,
                        expected_version: worker.version,
                        online: false,
                        capabilities: worker.capabilities,
                        last_seen_at: worker.last_seen_at,
                        health_retry_count: retry_count,
                        // Rejected credentials have no retry deadline: the
                        // worker's tasks wait until a probe succeeds, rather
                        // than retrying the credential against the worker's
                        // login limiter. Probes resume on a registration edit
                        // or a restart.
                        next_health_check_at: if authentication_failed {
                            None
                        } else {
                            Some(deadline(now, delay)?)
                        },
                        last_error: Some(failure.message().into_owned()),
                        updated_at: now,
                    },
                    None,
                )
            }
        };
        // Use the CAS result version, not a subsequent reload that may see a concurrent edit.
        let probed_version = update.expected_version + 1;
        let _write = stage.begin_write();
        match self.registry.refresh_health(update).await {
            Ok(record) => {
                if authentication_failed {
                    self.authentication_blocks.insert(record.id, probed_version);
                } else {
                    self.authentication_blocks.remove(&record.id);
                }
                if record.online && !was_online {
                    tracing::info!(worker_id = %record.id, workflows = record.capabilities.workflows.len(), "Worker online");
                } else if authentication_failed {
                    tracing::warn!(worker_id = %record.id, "Worker authentication failed; health checks paused until registration changes");
                } else if !record.online {
                    tracing::warn!(worker_id = %record.id, retry_count = record.health_retry_count, next_check_at = ?record.next_health_check_at, "Worker unavailable; health check will retry");
                }
                if let Some(catalog) = catalog {
                    cache.insert(&record.api_url, catalog);
                }
                Ok(())
            }
            Err(error)
                if matches!(
                    error.code(),
                    WorkerRegistryErrorCode::Conflict | WorkerRegistryErrorCode::NotFound
                ) =>
            {
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    }

    fn health_cadence(&self) -> Duration {
        Duration::from_secs(self.runtime_settings.timeout_settings().health_seconds)
    }
}

/// Ticks every `cadence`, starting one `cadence` from now.
fn ticker(cadence: Duration) -> Interval {
    let mut poll = interval_at(Instant::now() + cadence, cadence);
    poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
    poll
}

fn due(worker: &WorkerRecord, now: DateTime<Utc>) -> bool {
    worker.enabled
        && worker
            .next_health_check_at
            .is_none_or(|deadline| deadline <= now)
}

fn retry(worker: &WorkerRecord, settings: &RuntimeSettings) -> (u32, Duration) {
    let retry = settings.retry_settings();
    let retry_count = worker
        .health_retry_count
        .saturating_add(1)
        .min(retry.max_attempts);
    let exponent = worker.health_retry_count.min(63);
    let multiplier = 1_u64.checked_shl(exponent).unwrap_or(u64::MAX);
    let seconds = retry
        .initial_seconds
        .saturating_mul(multiplier)
        .min(retry.maximum_seconds);
    (retry_count, Duration::from_secs(seconds))
}

fn deadline(now: DateTime<Utc>, delay: Duration) -> Result<DateTime<Utc>, WorkerHealthError> {
    now.checked_add_signed(
        chrono::Duration::from_std(delay).map_err(|_| WorkerHealthError::DeadlineRange)?,
    )
    .ok_or(WorkerHealthError::DeadlineRange)
}
