//! Keeps the Controller's history bounded: batch `Idempotency-Key` receipts
//! always expire, and finished tasks are purged only when
//! `history.retention_days` is configured. A discarded task whose Worker
//! folder may still exist is kept until a sweep deletes that folder.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use tokio::time::{interval, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use crate::config::HistoryConfig;
use crate::domain::{TaskId, WorkerId};
use crate::paths::PathCapabilities;
use crate::persistence::{DurableChange, PersistenceError, Store, TaskRecord};
use crate::remote::{PayloadLimits, VidenoaClient};
use crate::scheduler::{
    local_files_unneeded, remove_task_workspace, DiscardedWorkerFolders, RuntimeSettings,
    WorkerFolderCleanup,
};

/// How often history is swept.
pub const HISTORY_SWEEP_INTERVAL: Duration = Duration::from_hours(1);
/// Days a batch `Idempotency-Key` replays its stored response.
pub const BATCH_RECEIPT_DAYS: i64 = 7;
const PURGE_PAGE: u32 = 200;
/// Most Worker folders one sweep tries to delete, so Workers that answer
/// slowly cannot stall it; the next sweep goes on from where it stopped.
pub const FOLDER_CLEANUPS_PER_SWEEP: usize = 100;

/// What one sweep removed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RetentionSweep {
    pub expired_batch_receipts: u64,
    pub purged_tasks: u64,
}

#[derive(Clone)]
pub struct HistoryRetention {
    store: Store,
    paths: PathCapabilities,
    retention_days: Option<NonZeroU32>,
    worker_folders: DiscardedWorkerFolders,
    /// The task after which the next sweep starts trying Worker folders.
    resume_after: Arc<Mutex<Option<TaskId>>>,
    /// Per Worker, the task whose folder deletion failed in the last sweep.
    /// The next sweep tries that Worker's later folders first, so one folder
    /// that keeps failing cannot hold up every other folder on its Worker.
    worker_resume_after: Arc<Mutex<HashMap<WorkerId, TaskId>>>,
}

impl HistoryRetention {
    /// `settings` and `limits` reach the Workers whose folders discarded
    /// tasks left behind.
    #[must_use]
    pub fn new(
        store: Store,
        paths: PathCapabilities,
        config: HistoryConfig,
        settings: RuntimeSettings,
        limits: PayloadLimits,
    ) -> Self {
        Self {
            worker_folders: DiscardedWorkerFolders::new(store.clone(), settings, limits),
            store,
            paths,
            retention_days: config.retention_days,
            resume_after: Arc::default(),
            worker_resume_after: Arc::default(),
        }
    }

    /// Sweeps history every `cadence` until `shutdown`, which also ends a
    /// sweep that is running.
    pub async fn run(self, cadence: Duration, shutdown: CancellationToken) {
        let mut ticks = interval(cadence);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = shutdown.cancelled() => return,
                _ = ticks.tick() => {}
            }
            match self.sweep_until(Utc::now(), &shutdown).await {
                Ok(sweep) => tracing::debug!(
                    expired_batch_receipts = sweep.expired_batch_receipts,
                    purged_tasks = sweep.purged_tasks,
                    "Swept task history"
                ),
                Err(error) => tracing::warn!(%error, "Task history sweep failed"),
            }
        }
    }

    /// Expires old batch receipts and, when retention is configured, purges
    /// finished tasks that nothing can use any more.
    ///
    /// # Errors
    /// Returns [`PersistenceError`] when history cannot be read or deleted.
    pub async fn sweep(&self, now: DateTime<Utc>) -> Result<RetentionSweep, PersistenceError> {
        self.sweep_until(now, &CancellationToken::new()).await
    }

    /// Sweeps as [`Self::sweep`] does, and stops early once `shutdown` is
    /// cancelled, without waiting for a Worker that has not answered.
    ///
    /// # Errors
    /// Returns [`PersistenceError`] when history cannot be read or deleted.
    pub async fn sweep_until(
        &self,
        now: DateTime<Utc>,
        shutdown: &CancellationToken,
    ) -> Result<RetentionSweep, PersistenceError> {
        let expired_batch_receipts = self
            .store
            .expire_batch_receipts(now - TimeDelta::days(BATCH_RECEIPT_DAYS))
            .await?;
        // A period reaching before the earliest representable date purges nothing.
        let cutoff = self
            .retention_days
            .and_then(|days| now.checked_sub_signed(TimeDelta::days(i64::from(days.get()))));
        let purged_tasks = match cutoff {
            Some(cutoff) => self.purge_finished(cutoff, shutdown).await?,
            None => 0,
        };
        Ok(RetentionSweep {
            expired_batch_receipts,
            purged_tasks,
        })
    }

    async fn purge_finished(
        &self,
        cutoff: DateTime<Utc>,
        shutdown: &CancellationToken,
    ) -> Result<u64, PersistenceError> {
        let start = *self
            .resume_after
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut sweep = PurgeSweep::default();
        sweep.folders.skip_through.clone_from(
            &self
                .worker_resume_after
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        // Tasks after where the last sweep ran out of folder deletions come
        // first, then the rest from the beginning, so the deletions every
        // sweep can afford reach each Worker folder in turn.
        self.purge_range(cutoff, start, None, &mut sweep, shutdown)
            .await?;
        if start.is_some() {
            self.purge_range(cutoff, None, start, &mut sweep, shutdown)
                .await?;
        }
        *self
            .resume_after
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = sweep
            .folders
            .exhausted
            .then_some(sweep.folders.last_tried)
            .flatten();
        {
            let mut cursors = self
                .worker_resume_after
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            // A sweep that reached every task tried each Worker's later
            // folders, so the earlier ones are due again; one that ran out
            // keeps only the cursors it did not pass with deletions to spare.
            if sweep.folders.exhausted {
                for worker_id in &sweep.folders.passed {
                    cursors.remove(worker_id);
                }
            } else {
                cursors.clear();
            }
            cursors.extend(sweep.folders.failed_at.drain());
        }
        if let Some(task_id) = sweep.last_purged {
            // A missing task makes clients refetch their lists.
            self.store.notify_change(DurableChange::Task(task_id));
        }
        Ok(sweep.purged)
    }

    /// Purges expired tasks with ids after `after` up to `until`, in id
    /// order. `TaskId` orders as its text in the database does.
    async fn purge_range(
        &self,
        cutoff: DateTime<Utc>,
        mut after: Option<TaskId>,
        until: Option<TaskId>,
        sweep: &mut PurgeSweep,
        shutdown: &CancellationToken,
    ) -> Result<(), PersistenceError> {
        loop {
            let page = self
                .store
                .finished_tasks_updated_before(cutoff, after, PURGE_PAGE)
                .await?;
            let Some(tail) = page.last() else {
                return Ok(());
            };
            after = Some(tail.id);
            for task in page {
                if shutdown.is_cancelled() || until.is_some_and(|until| task.id > until) {
                    return Ok(());
                }
                self.purge_task(&task, sweep, shutdown).await?;
            }
        }
    }

    async fn purge_task(
        &self,
        task: &TaskRecord,
        sweep: &mut PurgeSweep,
        shutdown: &CancellationToken,
    ) -> Result<(), PersistenceError> {
        // A failure Retry can still resume keeps its record and files.
        if !local_files_unneeded(task) {
            return Ok(());
        }
        let mut version = task.version;
        if task.discarded_worker_folder_pending {
            if !self
                .delete_worker_folder(task, &mut sweep.folders, shutdown)
                .await?
            {
                return Ok(());
            }
            // Clearing the flag bumped the version.
            version += 1;
        }
        // Files go first: once the row is gone, nothing releases them.
        if let Err(error) = remove_task_workspace(&self.paths, task.id).await {
            tracing::warn!(task_id = %task.id, %error, "Expired task kept its temporary files");
            return Ok(());
        }
        if self.store.purge_finished_task(task.id, version).await? {
            sweep.purged += 1;
            sweep.last_purged = Some(task.id);
        }
        Ok(())
    }

    /// Tries again to delete the Worker folder Discard left behind, and
    /// returns whether it is gone and the task's flag cleared. A Worker that
    /// is offline or fails is not tried again in the same sweep.
    async fn delete_worker_folder(
        &self,
        task: &TaskRecord,
        folders: &mut FolderCleanups,
        shutdown: &CancellationToken,
    ) -> Result<bool, PersistenceError> {
        let attempt = self.store.current_attempt(task.id).await?;
        let worker_id = attempt.as_ref().and_then(|a| a.attempt.worker_id);
        let (Some(attempt), Some(worker_id)) = (attempt, worker_id) else {
            // No Worker can reach a folder, as Discard found too; the flag
            // outlived a failure before Discard could clear it.
            return self
                .store
                .clear_discarded_worker_folder_pending(task.id)
                .await;
        };
        if folders.unavailable.contains(&worker_id)
            || (DiscardedWorkerFolders::needs_key_cancel(task, &attempt)
                && folders.no_key_cancel.contains(&worker_id))
        {
            return Ok(false);
        }
        // Folders up to the one that failed last time wait for a sweep that
        // tried the Worker's later folders. A sweep that reaches that folder
        // with deletions to spare goes on to them, or the sweep after it
        // resumes past it, so the next sweep may try the folder again.
        if let Some(last_failed) = folders.skip_through.get(&worker_id) {
            if task.id >= *last_failed && folders.tried < FOLDER_CLEANUPS_PER_SWEEP {
                folders.passed.insert(worker_id);
            }
            if task.id <= *last_failed {
                return Ok(false);
            }
        }
        if folders.tried >= FOLDER_CLEANUPS_PER_SWEEP {
            folders.exhausted = true;
            return Ok(false);
        }
        folders.tried += 1;
        folders.last_tried = Some(task.id);
        let client = match folders.clients.entry(worker_id) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let Some(client) = self.worker_folders.client(worker_id).await else {
                    folders.unavailable.insert(worker_id);
                    return Ok(false);
                };
                entry.insert(client)
            }
        };
        let outcome = tokio::select! {
            biased;
            () = shutdown.cancelled() => return Ok(false),
            outcome = DiscardedWorkerFolders::delete_with(client, task, &attempt) => outcome,
        };
        match outcome {
            WorkerFolderCleanup::Deleted => {
                self.store
                    .clear_discarded_worker_folder_pending(task.id)
                    .await
            }
            WorkerFolderCleanup::Kept => Ok(false),
            WorkerFolderCleanup::KeyCancelUnsupported => {
                folders.no_key_cancel.insert(worker_id);
                Ok(false)
            }
            WorkerFolderCleanup::WorkerUnavailable => {
                folders.unavailable.insert(worker_id);
                folders.failed_at.insert(worker_id, task.id);
                Ok(false)
            }
        }
    }
}

/// What one sweep purged so far.
#[derive(Default)]
struct PurgeSweep {
    purged: u64,
    last_purged: Option<TaskId>,
    folders: FolderCleanups,
}

/// Worker folder deletions tried in one sweep. Its clients, and any tunnel
/// they hold, end with the sweep.
#[derive(Default)]
struct FolderCleanups {
    tried: usize,
    /// Set when a folder was left for the next sweep for lack of budget.
    exhausted: bool,
    last_tried: Option<TaskId>,
    unavailable: HashSet<WorkerId>,
    /// Protocol-1 Workers, which cannot free a submission without a known job.
    no_key_cancel: HashSet<WorkerId>,
    /// Per Worker, the folder that failed in the last sweep: this sweep
    /// skips that Worker's folders up to it.
    skip_through: HashMap<WorkerId, TaskId>,
    /// Per Worker, the folder whose deletion failed in this sweep.
    failed_at: HashMap<WorkerId, TaskId>,
    /// Workers whose `skip_through` folder this sweep reached, or went past,
    /// with deletions to spare.
    passed: HashSet<WorkerId>,
    clients: HashMap<WorkerId, VidenoaClient>,
}
