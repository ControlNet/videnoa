use videnoa_controller::domain::{FailureCode, TaskStatus};
use videnoa_controller::lifecycle::{AdvanceCommand, LifecycleService, PublicationIntent};
use videnoa_controller::scheduler::{PublicationOutcome, TransferCheckpointPoint};

use crate::checkpoints::CheckpointGate;
use crate::mock_videnoa::journal::Route;
use crate::mock_videnoa::server::MockVidenoa;
use crate::support::{output_path, publish, verified_task};
use crate::transfer_support::{verified_path, zero_jitter, Fixture, PreparedTask, TestResult};

#[cfg(target_os = "linux")]
use std::os::unix::fs::PermissionsExt;

#[tokio::test]
async fn recovered_final_retries_parent_sync_before_finishing_publication() -> TestResult {
    // Given: rename completed before a crash and recovery pauses before re-synchronizing parents.
    let server = MockVidenoa::start().await?;
    let output = b"recovered final durability".repeat(1024);
    let (fixture, prepared) = verified_task(&server, &output).await?;
    let task = fixture.task(prepared.task_id).await?;
    let attempt = fixture.attempt(prepared.attempt_id).await?;
    LifecycleService::new(fixture.store.clone())
        .advance(
            &task,
            &attempt,
            AdvanceCommand::FinishVerification(PublicationIntent::direct()),
            fixture.now,
        )
        .await?;
    let destination = output_path(&fixture, &prepared).await?;
    tokio::fs::rename(
        verified_path(&fixture.temp_root, prepared.task_id),
        &destination,
    )
    .await?;
    let gate = CheckpointGate::new(TransferCheckpointPoint::PublicationFinalized);
    let executor = fixture.executor()?.with_checkpoint_observer(gate.clone());
    let task_id = prepared.task_id;
    let now = fixture.now;
    let publication = tokio::spawn(async move {
        let outcome = executor.publish(task_id, now, zero_jitter()?).await?;
        TestResult::Ok(outcome)
    });
    gate.wait().await?;
    let displaced_root = fixture.output_root.with_extension("sync-failure");
    tokio::fs::rename(&fixture.output_root, &displaced_root).await?;
    tokio::fs::create_dir(&fixture.output_root).await?;

    // When: the first parent sync fails, then the original root is restored and publication resumes.
    gate.release();
    let first = publication.await?;
    tokio::fs::remove_dir(&fixture.output_root).await?;
    tokio::fs::rename(&displaced_root, &fixture.output_root).await?;
    assert_eq!(first?, PublicationOutcome::Failed);
    let run_requests = server.counters().await.get(Route::Run);
    let retry = resume_publication(&fixture, &prepared).await?;

    // Then: the resumed stage re-synchronizes the matching final, completes cleanup, and never replays compute.
    assert_eq!(retry, PublicationOutcome::Completed);
    assert_eq!(
        fixture.task(prepared.task_id).await?.status,
        TaskStatus::Completed
    );
    assert_eq!(server.counters().await.get(Route::Run), run_requests);
    assert_eq!(tokio::fs::read(&destination).await?, output);
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn parent_sync_failure_after_rename_fails_the_task_resumably() -> TestResult {
    // Given: publication renamed its final and pauses before syncing the parent directories.
    let server = MockVidenoa::start().await?;
    let output = b"unsyncable parent publication".repeat(1024);
    let (fixture, prepared) = verified_task(&server, &output).await?;
    let gate = CheckpointGate::new(TransferCheckpointPoint::PublicationFinalized);
    let executor = fixture.executor()?.with_checkpoint_observer(gate.clone());
    let task_id = prepared.task_id;
    let now = fixture.now;
    let publication = tokio::spawn(async move {
        let outcome = executor.publish(task_id, now, zero_jitter()?).await?;
        TestResult::Ok(outcome)
    });
    gate.wait().await?;

    // When: the destination directory can no longer be opened for its fsync.
    std::fs::set_permissions(&fixture.output_root, std::fs::Permissions::from_mode(0o000))?;
    gate.release();
    let first = publication.await?;
    std::fs::set_permissions(&fixture.output_root, std::fs::Permissions::from_mode(0o700))?;

    // Then: the task fails with a resumable publication failure instead of a stage error.
    assert_eq!(first?, PublicationOutcome::Failed);
    let failed = fixture.task(prepared.task_id).await?;
    assert_eq!(failed.status, TaskStatus::Failed);
    assert_eq!(
        failed.failure.map(|failure| failure.failure_code),
        Some(FailureCode::PublicationFailed)
    );
    assert_eq!(
        resume_publication(&fixture, &prepared).await?,
        PublicationOutcome::Completed
    );
    assert_eq!(
        tokio::fs::read(output_path(&fixture, &prepared).await?).await?,
        output
    );
    Ok(())
}

async fn resume_publication(
    fixture: &Fixture,
    prepared: &PreparedTask,
) -> TestResult<PublicationOutcome> {
    let task = fixture.task(prepared.task_id).await?;
    let attempt = fixture.attempt(prepared.attempt_id).await?;
    LifecycleService::new(fixture.store.clone())
        .retry_downstream(&task, &attempt, fixture.now)
        .await?;
    assert_eq!(
        fixture.task(prepared.task_id).await?.status,
        TaskStatus::Publishing
    );
    publish(fixture, prepared).await
}
