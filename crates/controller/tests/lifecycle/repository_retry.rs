use videnoa_controller::domain::{AttemptId, RemoteJobId, SubmissionKey, TaskStatus};
use videnoa_controller::lifecycle::{
    AdvanceCommand, DownloadEvidence, DownstreamFailure, DurableAction, LifecycleErrorCode,
    LifecycleFailure, PublicationIntent, RemoteTerminalStatus, RequeueRetryCommand, ReserveCommand,
    TerminalRemoteEvidence, WorkspaceCleaned,
};
use videnoa_controller::persistence::Sha256Digest;

use super::support::{fixture, load_attempt, load_task, reserve, upload_evidence, TestResult};

#[tokio::test]
async fn downstream_retry_resumes_same_attempt_without_repeating_compute() -> TestResult {
    // Given: one remote-completed attempt that fails while downloading.
    let fixture = fixture().await?;
    let attempt_id = reserve(&fixture).await?;
    advance_to_downloading(&fixture, attempt_id).await?;
    let task = fixture
        .store
        .task(fixture.task_id)
        .await?
        .ok_or_else(|| std::io::Error::other("task missing"))?;
    let attempt = fixture
        .store
        .attempt(attempt_id)
        .await?
        .ok_or_else(|| std::io::Error::other("attempt missing"))?;
    fixture
        .service
        .fail(
            &task,
            Some(&attempt),
            LifecycleFailure::downstream(DownstreamFailure::Download, "download failed"),
            fixture.now,
        )
        .await?;
    let failed_task = fixture
        .store
        .task(fixture.task_id)
        .await?
        .ok_or_else(|| std::io::Error::other("task missing"))?;
    let failed_attempt = fixture
        .store
        .attempt(attempt_id)
        .await?
        .ok_or_else(|| std::io::Error::other("attempt missing"))?;

    // When: the failed downstream stage is explicitly retried.
    let committed = fixture
        .service
        .retry_downstream(&failed_task, &failed_attempt, fixture.now)
        .await?;

    // Then: the same attempt resumes downloading and no new submission key is created.
    let stored_task = fixture
        .store
        .task(fixture.task_id)
        .await?
        .ok_or_else(|| std::io::Error::other("task missing"))?;
    let attempts = fixture.store.task_attempts(fixture.task_id, 10).await?;
    assert_eq!(committed.action(), DurableAction::Download);
    assert_eq!(stored_task.status, TaskStatus::Downloading);
    assert_eq!(stored_task.attempt_count, 1);
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].attempt.id, attempt_id);
    assert!(failed_attempt.attempt.completed_at.is_some());
    assert_eq!(attempts[0].attempt.completed_at, None);
    Ok(())
}

#[tokio::test]
async fn discarded_failure_cannot_be_retried_or_discarded_again() -> TestResult {
    // Given: a download failure that Retry could resume.
    let fixture = fixture().await?;
    let attempt_id = reserve(&fixture).await?;
    advance_to_downloading(&fixture, attempt_id).await?;
    let task = fixture
        .store
        .task(fixture.task_id)
        .await?
        .ok_or_else(|| std::io::Error::other("task missing"))?;
    let attempt = fixture
        .store
        .attempt(attempt_id)
        .await?
        .ok_or_else(|| std::io::Error::other("attempt missing"))?;
    fixture
        .service
        .fail(
            &task,
            Some(&attempt),
            LifecycleFailure::downstream(DownstreamFailure::Download, "download failed"),
            fixture.now,
        )
        .await?;
    let failed = fixture
        .store
        .task(fixture.task_id)
        .await?
        .ok_or_else(|| std::io::Error::other("task missing"))?;

    // When: the operator discards it.
    let committed = fixture.service.discard(&failed, fixture.now).await?;

    // Then: it stays failed, and neither Retry nor Discard applies again.
    let discarded = fixture
        .store
        .task(fixture.task_id)
        .await?
        .ok_or_else(|| std::io::Error::other("task missing"))?;
    let attempt = fixture
        .store
        .attempt(attempt_id)
        .await?
        .ok_or_else(|| std::io::Error::other("attempt missing"))?;
    assert_eq!(committed.status(), TaskStatus::Failed);
    assert_eq!(discarded.status, TaskStatus::Failed);
    assert_eq!(discarded.discarded_at, Some(fixture.now));
    let retry = fixture
        .service
        .retry_downstream(&discarded, &attempt, fixture.now)
        .await;
    assert!(matches!(
        retry.map_err(|error| error.code()),
        Err(LifecycleErrorCode::IllegalCommand)
    ));
    let again = fixture.service.discard(&discarded, fixture.now).await;
    assert!(matches!(
        again.map_err(|error| error.code()),
        Err(LifecycleErrorCode::IllegalCommand)
    ));
    Ok(())
}

#[tokio::test]
async fn processing_retry_requeues_and_next_reservation_uses_new_identity() -> TestResult {
    // Given: a failed processing attempt with terminal remote and cleanup evidence.
    let fixture = fixture().await?;
    let old_attempt_id = reserve(&fixture).await?;
    let remote_job_id = fail_processing(&fixture, old_attempt_id).await?;
    let failed_task = fixture
        .store
        .task(fixture.task_id)
        .await?
        .ok_or_else(|| std::io::Error::other("task missing"))?;
    let failed_attempt = fixture
        .store
        .attempt(old_attempt_id)
        .await?
        .ok_or_else(|| std::io::Error::other("attempt missing"))?;
    let old_key = failed_attempt.attempt.submission_key;
    let evidence = |job_id| RequeueRetryCommand {
        requested_worker_id: fixture.worker_id,
        terminal: Some(TerminalRemoteEvidence::new(
            job_id,
            RemoteTerminalStatus::Cancelled,
        )),
        workspace: WorkspaceCleaned::new(fixture.task_id),
    };

    // When: evidence for another remote job is offered, nothing changes.
    let mismatch = fixture
        .service
        .retry_requeue(
            &failed_task,
            &failed_attempt,
            &evidence(RemoteJobId::random()),
            fixture.now,
        )
        .await;
    assert!(mismatch.is_err());

    // When: explicit processing retry requeues the task for the same Worker.
    let committed = fixture
        .service
        .retry_requeue(
            &failed_task,
            &failed_attempt,
            &evidence(remote_job_id),
            fixture.now,
        )
        .await?;
    let queued = fixture
        .store
        .task(fixture.task_id)
        .await?
        .ok_or_else(|| std::io::Error::other("task missing"))?;
    assert_eq!(committed.action(), DurableAction::None);
    assert_eq!(queued.status, TaskStatus::Queued);
    assert_eq!(queued.requested_worker_id, Some(fixture.worker_id));
    assert_eq!(queued.attempt_count, 1);

    // And: the next reservation creates a replacement attempt.
    let new_attempt_id = AttemptId::random();
    let new_key = SubmissionKey::random();
    fixture
        .service
        .reserve(&ReserveCommand {
            task_id: fixture.task_id,
            expected_task_version: queued.version,
            worker_id: fixture.worker_id,
            attempt_id: new_attempt_id,
            submission_key: new_key,
            reserved_at: fixture.now,
        })
        .await?;

    // Then: task paths stay immutable and both old and new attempt identities remain durable.
    let stored_task = fixture
        .store
        .task(fixture.task_id)
        .await?
        .ok_or_else(|| std::io::Error::other("task missing"))?;
    let old_attempt = fixture
        .store
        .attempt(old_attempt_id)
        .await?
        .ok_or_else(|| std::io::Error::other("old attempt missing"))?;
    let new_attempt = fixture
        .store
        .attempt(new_attempt_id)
        .await?
        .ok_or_else(|| std::io::Error::other("new attempt missing"))?;
    assert_eq!(stored_task.status, TaskStatus::Reserved);
    assert_eq!(stored_task.requested_worker_id, None);
    assert_eq!(stored_task.attempt_count, 2);
    assert_eq!(
        stored_task.request.input_path.as_str(),
        "/nas/input/episode.v1.mkv"
    );
    assert_eq!(
        stored_task.request.output_path.as_str(),
        "/nas/output/episode.final.mp4"
    );
    assert_eq!(old_attempt.attempt.status, TaskStatus::Failed);
    assert_eq!(old_attempt.attempt.submission_key, old_key);
    assert_eq!(new_attempt.attempt.status, TaskStatus::Reserved);
    assert_eq!(new_attempt.attempt.submission_key, new_key);
    assert_ne!(old_key, new_key);
    Ok(())
}

#[tokio::test]
async fn a_new_attempt_does_not_inherit_the_stage_times_of_the_failed_one() -> TestResult {
    // Given: an attempt that started its submission and then failed processing.
    let fixture = fixture().await?;
    let old_attempt_id = reserve(&fixture).await?;
    let remote_job_id = fail_processing(&fixture, old_attempt_id).await?;
    let failed_task = load_task(&fixture).await?;
    assert!(failed_task.lifecycle.submission_started_at.is_some());
    let failed_attempt = load_attempt(&fixture, old_attempt_id).await?;

    // When: the task is requeued.
    fixture
        .service
        .retry_requeue(
            &failed_task,
            &failed_attempt,
            &RequeueRetryCommand {
                requested_worker_id: fixture.worker_id,
                terminal: Some(TerminalRemoteEvidence::new(
                    remote_job_id,
                    RemoteTerminalStatus::Cancelled,
                )),
                workspace: WorkspaceCleaned::new(fixture.task_id),
            },
            fixture.now,
        )
        .await?;

    // Then: no stage time of the failed attempt is left on the task.
    let queued = load_task(&fixture).await?;
    assert_eq!(stage_times(&queued), [None; 11]);

    // When: stale stage times survive on a queued task anyway, as written by
    // an earlier version, and the task is reserved again.
    sqlx::query(
        "UPDATE tasks SET submission_started_at_ms = 1, processing_started_at_ms = 1,
             staged_at_ms = 1 WHERE id = ?",
    )
    .bind(fixture.task_id.to_string())
    .execute(fixture.store.database().pool())
    .await?;
    let queued = load_task(&fixture).await?;
    fixture
        .service
        .reserve(&ReserveCommand {
            task_id: fixture.task_id,
            expected_task_version: queued.version,
            worker_id: fixture.worker_id,
            attempt_id: AttemptId::random(),
            submission_key: SubmissionKey::random(),
            reserved_at: fixture.now,
        })
        .await?;

    // Then: the new attempt starts with only its reservation time.
    let reserved = load_task(&fixture).await?;
    let mut expected = [None; 11];
    expected[0] = Some(fixture.now);
    assert_eq!(stage_times(&reserved), expected);
    Ok(())
}

/// The task's stage times, reservation first.
fn stage_times(
    task: &videnoa_controller::persistence::TaskRecord,
) -> [Option<chrono::DateTime<chrono::Utc>>; 11] {
    let times = &task.lifecycle;
    [
        times.reserved_at,
        times.upload_started_at,
        times.staged_at,
        times.submission_started_at,
        times.processing_started_at,
        times.remote_completed_at,
        times.download_started_at,
        times.verified_at,
        times.publishing_started_at,
        times.remote_cleanup_started_at,
        times.completed_at,
    ]
}

#[tokio::test]
async fn completed_cleanup_clears_its_retry_schedule() -> TestResult {
    // Given: a remote cleanup that has a transfer retry scheduled.
    let fixture = fixture().await?;
    let attempt_id = reserve(&fixture).await?;
    advance_to_downloading(&fixture, attempt_id).await?;
    for command in [
        AdvanceCommand::FinishDownload(DownloadEvidence {
            size: 4,
            sha256: Sha256Digest::new([1; 32]),
        }),
        AdvanceCommand::FinishVerification(PublicationIntent::new(".videnoa-retry.staging")),
        AdvanceCommand::FinishPublication,
    ] {
        advance(&fixture, attempt_id, command).await?;
    }
    schedule_retry(&fixture, attempt_id).await?;

    // When: the cleanup finishes.
    advance(&fixture, attempt_id, AdvanceCommand::FinishCleanup).await?;

    // Then: the completed task and attempt show no pending retry.
    let task = load_task(&fixture).await?;
    let attempt = load_attempt(&fixture, attempt_id).await?;
    assert_eq!(task.status, TaskStatus::Completed);
    assert_eq!(task.retry.next_retry_at, None);
    assert_eq!(attempt.attempt.retry.next_retry_at, None);
    Ok(())
}

#[tokio::test]
async fn immediate_cancellation_clears_the_retry_schedule() -> TestResult {
    // Given: a reserved attempt carrying a retry schedule.
    let fixture = fixture().await?;
    let attempt_id = reserve(&fixture).await?;
    schedule_retry(&fixture, attempt_id).await?;
    let task = load_task(&fixture).await?;
    let attempt = load_attempt(&fixture, attempt_id).await?;

    // When: it is cancelled before any Worker work started.
    fixture
        .service
        .request_cancellation(&task, Some(&attempt), fixture.now)
        .await?;

    // Then: the cancelled task and attempt show no pending retry.
    let task = load_task(&fixture).await?;
    let attempt = load_attempt(&fixture, attempt_id).await?;
    assert_eq!(task.status, TaskStatus::Cancelled);
    assert_eq!(task.retry.next_retry_at, None);
    assert_eq!(attempt.attempt.retry.next_retry_at, None);
    Ok(())
}

/// Sets a pending retry on the task and its attempt, as a transfer retry does.
async fn schedule_retry(fixture: &super::support::Fixture, attempt_id: AttemptId) -> TestResult {
    let retry_at = fixture.now.timestamp_millis() + 60_000;
    sqlx::query("UPDATE tasks SET retry_count = 1, next_retry_at_ms = ? WHERE id = ?")
        .bind(retry_at)
        .bind(fixture.task_id.to_string())
        .execute(fixture.store.database().pool())
        .await?;
    sqlx::query("UPDATE task_attempts SET retry_count = 1, next_retry_at_ms = ? WHERE id = ?")
        .bind(retry_at)
        .bind(attempt_id.to_string())
        .execute(fixture.store.database().pool())
        .await?;
    assert!(load_task(fixture).await?.retry.next_retry_at.is_some());
    Ok(())
}

#[tokio::test]
async fn requeue_for_a_deleted_worker_conflicts() -> TestResult {
    // Given: a failed processing attempt, and a requested worker deleted meanwhile.
    let fixture = fixture().await?;
    let attempt_id = reserve(&fixture).await?;
    let remote_job_id = fail_processing(&fixture, attempt_id).await?;
    let failed_task = fixture
        .store
        .task(fixture.task_id)
        .await?
        .ok_or_else(|| std::io::Error::other("task missing"))?;
    let failed_attempt = fixture
        .store
        .attempt(attempt_id)
        .await?
        .ok_or_else(|| std::io::Error::other("attempt missing"))?;

    // When: the requeue commits against the missing worker.
    let result = fixture
        .service
        .retry_requeue(
            &failed_task,
            &failed_attempt,
            &RequeueRetryCommand {
                requested_worker_id: videnoa_controller::domain::WorkerId::random(),
                terminal: Some(TerminalRemoteEvidence::new(
                    remote_job_id,
                    RemoteTerminalStatus::Cancelled,
                )),
                workspace: WorkspaceCleaned::new(fixture.task_id),
            },
            fixture.now,
        )
        .await;

    // Then: it is a stale-state conflict, not an internal error, and nothing changes.
    assert_eq!(
        result.expect_err("missing worker must conflict").code(),
        LifecycleErrorCode::Conflict
    );
    let unchanged = fixture
        .store
        .task(fixture.task_id)
        .await?
        .ok_or_else(|| std::io::Error::other("task missing"))?;
    assert_eq!(unchanged.status, TaskStatus::Failed);
    assert_eq!(unchanged.version, failed_task.version);
    Ok(())
}

/// Advances an attempt to processing and fails it as cancelled by a Worker restart.
async fn fail_processing(
    fixture: &super::support::Fixture,
    attempt_id: AttemptId,
) -> TestResult<RemoteJobId> {
    let remote_job_id = advance_to_processing(fixture, attempt_id).await?;
    let task = fixture
        .store
        .task(fixture.task_id)
        .await?
        .ok_or_else(|| std::io::Error::other("task missing"))?;
    let attempt = fixture
        .store
        .attempt(attempt_id)
        .await?
        .ok_or_else(|| std::io::Error::other("attempt missing"))?;
    fixture
        .service
        .fail(
            &task,
            Some(&attempt),
            LifecycleFailure::restart_cancelled("worker restarted"),
            fixture.now,
        )
        .await?;
    Ok(remote_job_id)
}

async fn advance_to_processing(
    fixture: &super::support::Fixture,
    attempt_id: AttemptId,
) -> TestResult<RemoteJobId> {
    let commands = [
        AdvanceCommand::StartUpload,
        AdvanceCommand::FinishUpload(upload_evidence()),
        AdvanceCommand::StartSubmission,
    ];
    for command in commands {
        advance(fixture, attempt_id, command).await?;
    }
    let remote_job_id = RemoteJobId::random();
    advance(
        fixture,
        attempt_id,
        AdvanceCommand::PersistSubmission(videnoa_controller::lifecycle::SubmissionEvidence {
            remote_job_id,
            remote_input_path: videnoa_controller::domain::RemotePath::new("task/input.mkv"),
            remote_output_path: videnoa_controller::domain::RemotePath::new("task/output.mp4"),
        }),
    )
    .await?;
    Ok(remote_job_id)
}

async fn advance_to_downloading(
    fixture: &super::support::Fixture,
    attempt_id: AttemptId,
) -> TestResult {
    advance_to_processing(fixture, attempt_id).await?;
    advance(fixture, attempt_id, AdvanceCommand::FinishProcessing).await?;
    advance(fixture, attempt_id, AdvanceCommand::StartDownload).await
}

async fn advance(
    fixture: &super::support::Fixture,
    attempt_id: AttemptId,
    command: AdvanceCommand,
) -> TestResult {
    let task = fixture
        .store
        .task(fixture.task_id)
        .await?
        .ok_or_else(|| std::io::Error::other("task missing"))?;
    let attempt = fixture
        .store
        .attempt(attempt_id)
        .await?
        .ok_or_else(|| std::io::Error::other("attempt missing"))?;
    fixture
        .service
        .advance(&task, &attempt, command, fixture.now)
        .await?;
    Ok(())
}
