use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::sync::broadcast;
use tokio::task::JoinSet;
use tokio::time::sleep;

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

        loop {
            // The cadence is a live setting: follow it, and keep the catalog
            // lifetime equal to it.
            let live = self.health_cadence();
            if live != cadence {
                cadence = live;
                cache = CapabilityCache::new(SystemClock::new(), cadence);
            }
            let delay = self.refresh_due(&mut cache, cadence).await?;
            if cancellation.is_cancelled() {
                return Ok(());
            }
            tokio::select! {
                biased;
                () = cancellation.cancelled() => return Ok(()),
                received = self.wakeups.recv() => {
                    if matches!(received, Err(broadcast::error::RecvError::Closed)) {
                        return Ok(());
                    }
                }
                () = sleep(delay) => {}
            }
        }
    }

    async fn refresh_due(
        &mut self,
        cache: &mut CapabilityCache<SystemClock>,
        cadence: Duration,
    ) -> Result<Duration, WorkerHealthError> {
        let now = Utc::now();
        let workers = self.store.workers().await?;
        self.authentication_blocks
            .retain(|id, _| workers.iter().any(|worker| worker.id == *id));
        let mut pending: VecDeque<_> = workers
            .iter()
            .filter(|worker| match self.authentication_blocks.get(&worker.id) {
                Some(version) => worker.enabled && *version != worker.version,
                None => due(worker, now, cadence),
            })
            .cloned()
            .collect();
        let probed_any = !pending.is_empty();
        let cancellation = self.shutdown.cancellation_token();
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
                let observed_at = cache.now();
                let settings = self.runtime_settings.clone();
                let limits = self.payload_limits;
                probes.spawn(probe(
                    worker,
                    cached,
                    observed_at,
                    settings,
                    limits,
                    cancellation.clone(),
                    stage,
                ));
            }
            // On shutdown, dropping the set aborts the probes still waiting on
            // a Worker, which releases their stages so the drain can finish.
            let joined = tokio::select! {
                joined = probes.join_next() => joined,
                () = cancellation.cancelled() => return Ok(Duration::ZERO),
            };
            let Some(joined) = joined else {
                break;
            };
            let Some(outcome) = joined? else {
                // Cancelled by shutdown.
                continue;
            };
            self.persist(outcome, cache, Utc::now()).await?;
        }
        let workers = if probed_any {
            self.store.workers().await?
        } else {
            workers
        };
        Ok(next_wakeup_delay(
            &workers,
            &self.authentication_blocks,
            Utc::now(),
            cadence,
        ))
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
                observed_at,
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
                fetched.then_some((catalog, observed_at)),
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
                if let Some((catalog, observed_at)) = catalog {
                    cache.insert_at(&record.api_url, catalog, observed_at);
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

/// Computes the delay until the earliest enabled, non-blocked worker becomes due,
/// bounded above by `cadence` so live cadence reductions are still observed.
fn next_wakeup_delay(
    workers: &[WorkerRecord],
    authentication_blocks: &HashMap<WorkerId, u64>,
    now: DateTime<Utc>,
    cadence: Duration,
) -> Duration {
    workers
        .iter()
        .filter(|worker| worker.enabled)
        .filter(|worker| {
            authentication_blocks
                .get(&worker.id)
                .is_none_or(|version| *version != worker.version)
        })
        .map(|worker| match effective_deadline(worker, cadence) {
            None => Duration::ZERO,
            Some(target) => (target - now).to_std().unwrap_or(Duration::ZERO),
        })
        .min()
        .map_or(cadence, |delay| delay.min(cadence))
}

fn effective_deadline(worker: &WorkerRecord, cadence: Duration) -> Option<DateTime<Utc>> {
    let capped = if worker.online {
        worker.last_seen_at.and_then(|seen| {
            chrono::Duration::from_std(cadence)
                .ok()
                .and_then(|delta| seen.checked_add_signed(delta))
        })
    } else {
        None
    };
    worker
        .next_health_check_at
        .map(|deadline| capped.map_or(deadline, |cap| deadline.min(cap)))
}

fn due(worker: &WorkerRecord, now: DateTime<Utc>, cadence: Duration) -> bool {
    worker.enabled && effective_deadline(worker, cadence).is_none_or(|deadline| deadline <= now)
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

/// Computes the next health check timestamp, rounding any sub-millisecond remainder
/// up to the next millisecond so SQLite millisecond storage never moves a deadline
/// earlier than `now + delay`.
fn deadline(now: DateTime<Utc>, delay: Duration) -> Result<DateTime<Utc>, WorkerHealthError> {
    let target = now
        .checked_add_signed(
            chrono::Duration::from_std(delay).map_err(|_| WorkerHealthError::DeadlineRange)?,
        )
        .ok_or(WorkerHealthError::DeadlineRange)?;
    let sub_ms_nanos = target.timestamp_subsec_nanos() % 1_000_000;
    if sub_ms_nanos == 0 {
        Ok(target)
    } else {
        target
            .checked_add_signed(chrono::Duration::nanoseconds(i64::from(
                1_000_000 - sub_ms_nanos,
            )))
            .ok_or(WorkerHealthError::DeadlineRange)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::Duration;

    use chrono::{DateTime, Utc};

    use crate::domain::{ComputeSlots, WorkerApiUrl, WorkerCapabilities, WorkerId, WorkerName};
    use crate::persistence::WorkerRecord;

    use super::{deadline, due, next_wakeup_delay};

    fn worker(
        enabled: bool,
        version: u64,
        next_health_check_at: Option<DateTime<Utc>>,
    ) -> WorkerRecord {
        let now = DateTime::from_timestamp_millis(1_700_000_000_000).expect("timestamp");
        WorkerRecord {
            id: WorkerId::random(),
            name: WorkerName::new("worker"),
            api_url: WorkerApiUrl::parse("http://127.0.0.1:3000").expect("url"),
            password: None,
            enabled,
            compute_slots: ComputeSlots::try_from(1).expect("slot"),
            version,
            online: true,
            capabilities: WorkerCapabilities {
                workflows: Vec::new(),
                invalid_workflows: Vec::new(),
                refreshed_at: None,
            },
            last_seen_at: Some(now),
            last_assigned_at: None,
            health_retry_count: 0,
            next_health_check_at,
            last_error: None,
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn next_wakeup_delay_targets_earliest_due_worker_without_waiting_another_cadence() {
        let now = DateTime::from_timestamp_millis(1_700_000_000_000).expect("timestamp");
        let cadence = Duration::from_secs(10);
        let blocks = HashMap::new();

        // No workers -> fall back to full cadence.
        assert_eq!(next_wakeup_delay(&[], &blocks, now, cadence), cadence);

        // Disabled worker is ignored.
        let disabled = worker(false, 1, Some(now + chrono::Duration::milliseconds(50)));
        assert_eq!(
            next_wakeup_delay(&[disabled], &blocks, now, cadence),
            cadence
        );

        // A worker whose deadline is 15 ms past a tick only waits 15 ms, not 10 s.
        let slightly_after = worker(true, 1, Some(now + chrono::Duration::milliseconds(15)));
        let later = worker(true, 1, Some(now + chrono::Duration::seconds(9)));
        assert_eq!(
            next_wakeup_delay(&[later, slightly_after], &blocks, now, cadence),
            Duration::from_millis(15)
        );

        // Long retry backoff is bounded by cadence so live settings updates still run.
        let backed_off = worker(true, 1, Some(now + chrono::Duration::seconds(60)));
        assert_eq!(
            next_wakeup_delay(&[backed_off], &blocks, now, cadence),
            cadence
        );

        // Auth-blocked workers at the blocked version are skipped; edited versions wake at once.
        let blocked = worker(true, 2, None);
        let mut auth_blocks = HashMap::from([(blocked.id, 2)]);
        assert_eq!(
            next_wakeup_delay(std::slice::from_ref(&blocked), &auth_blocks, now, cadence),
            cadence
        );
        auth_blocks.insert(blocked.id, 1);
        assert_eq!(
            next_wakeup_delay(&[blocked], &auth_blocks, now, cadence),
            Duration::ZERO
        );
    }

    #[test]
    fn deadline_rounds_up_submillisecond_remainder() {
        let exact = DateTime::from_timestamp(1_700_000_000, 5_000_000).expect("timestamp");
        assert_eq!(
            deadline(exact, Duration::from_secs(10)).expect("deadline"),
            DateTime::from_timestamp(1_700_000_010, 5_000_000).expect("timestamp")
        );

        let fractional = DateTime::from_timestamp(1_700_000_000, 5_200_000).expect("timestamp");
        assert_eq!(
            deadline(fractional, Duration::from_secs(10)).expect("deadline"),
            DateTime::from_timestamp(1_700_000_010, 6_000_000).expect("timestamp")
        );
    }

    #[test]
    fn lowered_cadence_clamps_online_workers_without_breaking_offline_backoff() {
        let now = DateTime::from_timestamp_millis(1_700_000_000_000).expect("timestamp");
        let cadence = Duration::from_secs(10);
        let blocks = HashMap::new();

        // Online worker whose old 3600 s deadline has not arrived, but last_seen_at + 10 s has passed.
        let mut stale_online = worker(true, 1, Some(now + chrono::Duration::seconds(3_585)));
        stale_online.last_seen_at = Some(now - chrono::Duration::seconds(15));
        assert!(due(&stale_online, now, cadence));
        assert_eq!(
            next_wakeup_delay(&[stale_online], &blocks, now, cadence),
            Duration::ZERO
        );

        // Online worker whose clamped deadline is 6 s from now wakes in 6 s, not 10 s.
        let mut upcoming_online = worker(true, 1, Some(now + chrono::Duration::seconds(3_596)));
        upcoming_online.last_seen_at = Some(now - chrono::Duration::seconds(4));
        assert!(!due(&upcoming_online, now, cadence));
        assert_eq!(
            next_wakeup_delay(&[upcoming_online], &blocks, now, cadence),
            Duration::from_secs(6)
        );

        // Offline backed-off worker preserves its backoff deadline even when last_seen_at is old.
        let mut offline_backoff = worker(false, 1, Some(now + chrono::Duration::seconds(45)));
        offline_backoff.enabled = true;
        offline_backoff.online = false;
        offline_backoff.last_seen_at = Some(now - chrono::Duration::seconds(60));
        assert!(!due(&offline_backoff, now, cadence));
        assert_eq!(
            next_wakeup_delay(&[offline_backoff], &blocks, now, cadence),
            cadence
        );

        // Online worker with no last_seen_at falls back to next_health_check_at unchanged.
        let mut unseen_online = worker(true, 1, Some(now + chrono::Duration::seconds(20)));
        unseen_online.last_seen_at = None;
        assert!(!due(&unseen_online, now, cadence));
        assert_eq!(
            next_wakeup_delay(&[unseen_online], &blocks, now, cadence),
            cadence
        );
    }
}
