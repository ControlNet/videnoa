use std::time::Duration;

use videnoa_controller::domain::{FailureCode, FailureStage, Task, TaskDetailResponse, TaskStatus};

use crate::mock_videnoa::checkpoints::Checkpoint;
use crate::mock_videnoa::domain::CancelReason;
use crate::mock_videnoa::faults::{DeleteOutcome, Fault};
use crate::mock_videnoa::journal::Route;
use crate::mock_videnoa::server::MockVidenoa;
use crate::support::{ControllerFixture, TestResult};

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn accepted_processing_cancellation_converges_without_compute_replay() -> TestResult {
    let worker = MockVidenoa::start_persistent().await?;
    let fixture = ControllerFixture::start().await?;
    let registered = fixture.register_worker(&worker, "accepted-cancel").await?;
    let run = worker
        .pause(Checkpoint::AfterRunPersistedBeforeResponse)
        .await;
    let task = fixture
        .create_task("accepted-cancel", b"input-video")
        .await?;
    worker.await_checkpoint(&run).await?;
    worker.release(run).await?;
    wait_for_status(&fixture, &task, TaskStatus::Processing).await?;

    assert_eq!(fixture.cancel_status(&task).await?, reqwest::StatusCode::OK);
    let cancelled = wait_for_status(&fixture, &task, TaskStatus::Cancelled).await?;

    let [attempt] = cancelled.attempts.as_slice() else {
        return Err(
            std::io::Error::other("cancellation did not retain exactly one attempt").into(),
        );
    };
    assert_eq!(attempt.status, TaskStatus::Cancelled);
    assert_eq!(cancelled.task.attempt_count, 1);
    let capacity = fixture.store.worker_capacity(registered.id).await?;
    assert_eq!(capacity.used_slots, 0);
    assert_eq!(capacity.assigned_tasks, 0);
    assert_eq!(capacity.processing_tasks, 0);
    assert_eq!(capacity.active_uploads, 0);
    assert_eq!(capacity.active_downloads, 0);
    let counters = worker.counters().await;
    assert_eq!(counters.get(Route::Run), 1);
    assert_eq!(counters.get(Route::JobCancel), 1);
    assert_eq!(worker.job_count().await, 0);
    assert_eq!(worker.file_count().await, 0);
    assert!(!fixture.temp_root.join(task.id.to_string()).exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn rejected_cancellation_cleanup_persists_task_local_failure() -> TestResult {
    let worker = MockVidenoa::start_persistent().await?;
    let fixture = ControllerFixture::start().await?;
    fixture
        .register_worker(&worker, "rejected-cancel-cleanup")
        .await?;
    let run = worker
        .pause(Checkpoint::AfterRunPersistedBeforeResponse)
        .await;
    let task = fixture
        .create_task("rejected-cancel-cleanup", b"input-video")
        .await?;
    worker.await_checkpoint(&run).await?;
    worker.release(run).await?;
    wait_for_status(&fixture, &task, TaskStatus::Processing).await?;
    worker
        .set_fault(Fault::DeleteScript(vec![DeleteOutcome::ClientError]))
        .await;

    assert_eq!(fixture.cancel_status(&task).await?, reqwest::StatusCode::OK);
    let failed = wait_for_status(&fixture, &task, TaskStatus::Failed).await?;

    let failure = failed
        .task
        .failure
        .ok_or_else(|| std::io::Error::other("cleanup rejection did not retain failure proof"))?;
    assert_eq!(failure.failure_stage, FailureStage::RemoteCleanup);
    assert_eq!(failure.failure_code, FailureCode::CleanupFailed);
    assert!(!failure.retryable);
    assert_eq!(worker.counters().await.get(Route::DeleteFile), 1);
    assert_eq!(worker.counters().await.get(Route::Run), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn discard_after_rejected_cancellation_cleanup_deletes_the_worker_folder() -> TestResult {
    // Given: a processing task whose job stops a while after the cancel
    // request, on a worker that rejects the first delete of its folder.
    let worker = MockVidenoa::start_persistent().await?;
    let fixture = ControllerFixture::start().await?;
    fixture
        .register_worker(&worker, "discard-after-cleanup")
        .await?;
    let task = fixture
        .create_task("discard-after-cleanup", b"input-video")
        .await?;
    wait_for_status(&fixture, &task, TaskStatus::Processing).await?;
    let job_id = fixture
        .store
        .current_attempt(task.id)
        .await?
        .and_then(|attempt| attempt.attempt.remote_job_id)
        .ok_or_else(|| std::io::Error::other("remote job id missing"))?
        .to_string();
    worker.set_fault(Fault::SlowJobCancellation).await;
    worker
        .set_fault(Fault::DeleteScript(vec![DeleteOutcome::ClientError]))
        .await;

    // When: the operator cancels it and the job stops.
    assert_eq!(fixture.cancel_status(&task).await?, reqwest::StatusCode::OK);
    worker
        .request_cancel(&job_id, CancelReason::User, true)
        .await?;

    // Then: the folder delete fails the task, and the stopped job is kept,
    // since it is what shows that nothing uses the folder any more.
    let failed = wait_for_status(&fixture, &task, TaskStatus::Failed).await?;
    assert_eq!(
        failed.task.failure.map(|failure| failure.failure_code),
        Some(FailureCode::CleanupFailed)
    );
    assert_eq!(worker.job_count().await, 1);
    assert!(worker.file_count().await > 0);

    // When: the operator fixes the folder and discards the task.
    assert_eq!(
        fixture.discard_status(&task).await?,
        reqwest::StatusCode::OK
    );

    // Then: the folder is deleted and nothing is left for retention to retry.
    assert_eq!(worker.file_count().await, 0);
    let pending: i64 =
        sqlx::query_scalar("SELECT discarded_worker_folder_pending FROM tasks WHERE id = ?")
            .bind(task.id.to_string())
            .fetch_one(fixture.store.database().pool())
            .await?;
    assert_eq!(pending, 0);
    Ok(())
}

async fn wait_for_status(
    fixture: &ControllerFixture,
    task: &Task,
    status: TaskStatus,
) -> TestResult<TaskDetailResponse> {
    tokio::time::timeout(
        crate::mock_videnoa::deadline::eventually(Duration::from_secs(10)),
        async {
            loop {
                let detail = fixture.task(task).await?;
                if detail.task.status == status {
                    return Ok::<_, Box<dyn std::error::Error + Send + Sync>>(detail);
                }
                tokio::task::yield_now().await;
            }
        },
    )
    .await
    .map_err(|_| std::io::Error::other("task did not reach cancellation status"))?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reconciling_a_terminal_task_leaves_it_terminal() -> TestResult {
    // Given: a task cancelled before any worker took it, so it has no worker or attempt.
    let fixture = ControllerFixture::start().await?;
    let task = fixture
        .create_task("terminal-reconcile", b"input-video")
        .await?;
    assert_eq!(fixture.cancel_status(&task).await?, reqwest::StatusCode::OK);
    wait_for_status(&fixture, &task, TaskStatus::Cancelled).await?;

    // When: a stale stage reconciles it again.
    let report = fixture
        .reconciler()?
        .reconcile_task_id(task.id, chrono::Utc::now())
        .await?;

    // Then: the terminal outcome stays as it was.
    assert_eq!(
        report.command_kind(task.id),
        Some(videnoa_controller::recovery::RecoveryCommandKind::Terminal)
    );
    let durable = fixture.store.task(task.id).await?.expect("task");
    assert_eq!(durable.status, TaskStatus::Cancelled);
    assert!(durable.failure.is_none());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn abandoning_during_submission_cancellation_stop_completes_terminally() -> TestResult {
    // Given: a cancelled Submitting task whose accepted run lost its receipt.
    let (fixture, worker, task, retry_at) =
        crate::remote_scope::submitting_task_with_lost_receipt("abandon-during-cancel-stop")
            .await?;
    crate::remote_scope::request_cancellation(&fixture, &task).await?;
    let poll = worker.pause(Checkpoint::BeforePollResponse).await;
    let reconciler = fixture.reconciler()?;
    let cancelling = tokio::spawn({
        let reconciler = reconciler.clone();
        let task_id = task.id;
        async move { reconciler.reconcile_task_id(task_id, retry_at).await }
    });
    worker.await_checkpoint(&poll).await?;

    // When: the operator abandons the task while stop_remote_job is polling the worker.
    let (durable_task, durable_attempt) = crate::support::coherent_task_attempt(
        &fixture,
        &task,
        TaskStatus::Processing,
        "abandon while cancel_submission stops the remote job",
    )
    .await?;
    videnoa_controller::lifecycle::LifecycleService::new(fixture.store.clone())
        .abandon(&durable_task, &durable_attempt, chrono::Utc::now())
        .await
        .map_err(|error| {
            crate::support::lifecycle_operation_error(
                "abandon while cancel_submission stops the remote job",
                &durable_task,
                &durable_attempt,
                error,
            )
        })?;
    worker.release(poll).await?;

    // Then: reconciliation sees the terminal task instead of returning fatal IllegalCommand.
    let report = cancelling.await??;
    assert_eq!(
        report.command_kind(task.id),
        Some(videnoa_controller::recovery::RecoveryCommandKind::Terminal)
    );
    let durable = fixture.store.task(task.id).await?.expect("task");
    assert_eq!(durable.status, TaskStatus::Failed);
    assert_eq!(
        durable.failure.map(|failure| failure.failure_code),
        Some(FailureCode::WorkerUnavailable)
    );
    Ok(())
}
