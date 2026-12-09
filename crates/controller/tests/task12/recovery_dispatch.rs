use std::time::Duration;

use videnoa_controller::domain::TaskStatus;
use videnoa_controller::lifecycle::JitterSample;
use videnoa_controller::persistence::SettingsUpdate;
use videnoa_controller::recovery::{
    Reconciler, RecoveryCommandKind, RecoveryConfig, ShutdownCoordinator,
};
use videnoa_controller::remote::{PayloadLimits, RemoteTimeouts};
use videnoa_controller::scheduler::TransferError;

use crate::mock_videnoa::faults::{Fault, ResponseFault};
use crate::mock_videnoa::journal::Route;
use crate::mock_videnoa::server::MockVidenoa;
use crate::support::{Fixture, TestResult};

#[tokio::test]
async fn recovery_dispatch_defers_persisted_pause_without_losing_reservation() -> TestResult {
    // Given: startup recovery sees reserved upload work while pause is durable.
    let server = MockVidenoa::start().await?;
    let fixture = Fixture::new(&server, 1, 1).await?;
    let prepared = fixture.reserved_task(vec![67_u8; 20_000]).await?;
    let settings = fixture.store.config_manager().settings()?;
    let mut scheduler = settings.scheduler;
    scheduler.paused = true;
    fixture
        .store
        .config_manager()
        .update_settings(&SettingsUpdate {
            expected_version: settings.version,
            scheduler,
            timeouts: settings.timeouts,
            retry: settings.retry,
            updated_at: fixture.now,
        })
        .await?;
    let reconciler = reconciler(&fixture)?;
    let report = reconciler.reconcile_startup(fixture.now).await?;

    // When: the production startup dispatcher consumes the upload command.
    let advanced = fixture
        .executor()?
        .dispatch_recovery(&report, fixture.now, JitterSample::default())
        .await?;

    // Then: startup succeeds, issues no PUT, and retains the reservation for resume.
    assert_eq!(advanced, []);
    assert_eq!(
        fixture.task(prepared.task_id).await?.status,
        videnoa_controller::domain::TaskStatus::Reserved
    );
    assert_eq!(server.counters().await.get(Route::Upload), 0);
    Ok(())
}

#[tokio::test]
async fn recovery_dispatch_executes_upload_through_production_executor() -> TestResult {
    // Given: startup reconciliation emits upload work for a durable reserved task.
    let server = MockVidenoa::start().await?;
    let fixture = Fixture::new(&server, 1, 1).await?;
    let prepared = fixture.reserved_task(vec![23_u8; 20_000]).await?;
    let reconciler = reconciler(&fixture)?;
    let report = reconciler.reconcile_startup(fixture.now).await?;
    assert_eq!(
        report.command_kind(prepared.task_id),
        Some(RecoveryCommandKind::Upload)
    );

    // When: the production recovery dispatcher consumes the durable report.
    let advanced = fixture
        .executor()?
        .dispatch_recovery(&report, fixture.now, JitterSample::default())
        .await?;
    let followup = reconciler
        .reconcile_task_id(prepared.task_id, fixture.now)
        .await?;

    // Then: a real PUT/stat advances into submission without a test-only direct transfer call.
    assert_eq!(advanced, vec![prepared.task_id]);
    assert_eq!(
        fixture.task(prepared.task_id).await?.status,
        videnoa_controller::domain::TaskStatus::Processing
    );
    assert_eq!(
        followup.command_kind(prepared.task_id),
        Some(RecoveryCommandKind::Poll)
    );
    assert_eq!(server.counters().await.get(Route::Upload), 1);
    assert_eq!(server.counters().await.get(Route::Run), 1);
    Ok(())
}

#[tokio::test]
async fn recovery_dispatch_executes_download_through_production_executor() -> TestResult {
    // Given: startup reconciliation emits download work for confirmed remote completion.
    let server = MockVidenoa::start().await?;
    let fixture = Fixture::new(&server, 1, 1).await?;
    let output = vec![61_u8; 20_000];
    let prepared = fixture.remote_completed(&server, &output).await?;
    let reconciler = reconciler(&fixture)?;
    let report = reconciler.reconcile_startup(fixture.now).await?;
    assert_eq!(
        report.command_kind(prepared.task_id),
        Some(RecoveryCommandKind::Download)
    );

    // When: the production recovery dispatcher consumes the durable report.
    let advanced = fixture
        .executor()?
        .dispatch_recovery(&report, fixture.now, JitterSample::default())
        .await?;

    // Then: the real stat/GET path advances the task to verification.
    assert_eq!(advanced, vec![prepared.task_id]);
    assert_eq!(
        fixture.task(prepared.task_id).await?.status,
        videnoa_controller::domain::TaskStatus::Verifying
    );
    assert_eq!(server.counters().await.get(Route::Download), 1);
    Ok(())
}

#[tokio::test]
async fn malformed_upload_recovery_fails_the_task_instead_of_looping() -> TestResult {
    // Given: reserved upload work whose attempt retry state disagrees with its task.
    let server = MockVidenoa::start().await?;
    let fixture = Fixture::new(&server, 1, 1).await?;
    let prepared = fixture.reserved_task(vec![29_u8; 20_000]).await?;
    let report = reconciler(&fixture)?.reconcile_startup(fixture.now).await?;
    sqlx::query("UPDATE task_attempts SET retry_count = retry_count + 1 WHERE task_id = ?")
        .bind(prepared.task_id.to_string())
        .execute(fixture.store.database().pool())
        .await?;

    // When: the dispatcher reaches the malformed upload.
    fixture
        .executor()?
        .dispatch_recovery(&report, fixture.now, JitterSample::default())
        .await?;

    // Then: the task fails as ambiguous rather than deferring forever.
    let task = fixture.task(prepared.task_id).await?;
    assert_eq!(task.status, videnoa_controller::domain::TaskStatus::Failed);
    assert_eq!(
        task.failure.map(|failure| failure.failure_code),
        Some(videnoa_controller::domain::FailureCode::RemoteStateAmbiguous)
    );
    assert_eq!(server.counters().await.get(Route::Upload), 0);
    Ok(())
}

#[tokio::test]
async fn rejected_credentials_on_upload_wait_for_the_worker() -> TestResult {
    // Given: reserved upload work, and a worker whose password was changed.
    let server = MockVidenoa::start().await?;
    let fixture = Fixture::new(&server, 1, 1).await?;
    let prepared = fixture.reserved_task(vec![31_u8; 20_000]).await?;
    server.require_password("rotated-on-the-worker").await;

    // When: the upload is rejected, and the stage hands the rejection to the worker's health.
    let error = fixture
        .executor()?
        .upload(prepared.task_id, fixture.now, JitterSample::default())
        .await
        .expect_err("the worker rejects the upload");
    let TransferError::WorkerRejected(rejection) = error else {
        return Err(format!("unexpected upload error: {error:?}").into());
    };
    reconciler(&fixture)?
        .defer_rejected_worker(prepared.task_id, &rejection, fixture.now)
        .await?;

    // Then: no transfer retry is spent, nothing else is sent, and the worker is blocked.
    let task = fixture.task(prepared.task_id).await?;
    assert_eq!(task.status, TaskStatus::Uploading);
    assert_eq!(task.retry.retry_count, 0);
    assert_eq!(server.counters().await.get(Route::Stat), 0);
    let worker = fixture
        .store
        .worker(fixture.worker_id)
        .await?
        .ok_or("worker missing")?;
    assert!(!worker.online);
    assert_eq!(
        worker.last_error.as_deref(),
        Some("worker authentication failed; check the saved worker password")
    );
    assert_eq!(worker.next_health_check_at, None);
    Ok(())
}

#[tokio::test]
async fn rate_limited_download_waits_for_the_worker() -> TestResult {
    // Given: download work whose output stat is rate limited.
    let server = MockVidenoa::start().await?;
    let fixture = Fixture::new(&server, 1, 1).await?;
    let prepared = fixture
        .remote_completed(&server, &vec![37_u8; 20_000])
        .await?;
    server
        .set_fault(Fault::Response(ResponseFault {
            route: Route::Stat,
            status: 429,
            body: b"{}".to_vec(),
        }))
        .await;

    // When: the download stage asks for the output.
    let Err(TransferError::WorkerRejected(rejection)) = fixture
        .executor()?
        .download(prepared.task_id, fixture.now, JitterSample::default())
        .await
    else {
        return Err("the worker's rate limit did not defer the download".into());
    };
    reconciler(&fixture)?
        .defer_rejected_worker(prepared.task_id, &rejection, fixture.now)
        .await?;

    // Then: no transfer retry is spent and the worker backs off.
    let task = fixture.task(prepared.task_id).await?;
    assert_eq!(task.status, TaskStatus::Downloading);
    assert_eq!(task.retry.retry_count, 0);
    assert_eq!(server.counters().await.get(Route::Download), 0);
    let worker = fixture
        .store
        .worker(fixture.worker_id)
        .await?
        .ok_or("worker missing")?;
    assert!(!worker.online);
    assert!(worker.next_health_check_at > Some(fixture.now));
    Ok(())
}

#[tokio::test]
async fn mismatched_task_and_attempt_snapshots_return_attempt_mismatch_without_remote_io(
) -> TestResult {
    // Given: a reserved task whose attempt snapshot moved to a different status.
    let server = MockVidenoa::start().await?;
    let fixture = Fixture::new(&server, 1, 1).await?;
    let prepared = fixture.reserved_task(vec![41_u8; 4_096]).await?;
    sqlx::query("UPDATE task_attempts SET status = 'cancelled' WHERE task_id = ?")
        .bind(prepared.task_id.to_string())
        .execute(fixture.store.database().pool())
        .await?;

    // When: reconciliation and transfer observe the disagreeing snapshots.
    let reconcile_error = reconciler(&fixture)?
        .reconcile_task_id(prepared.task_id, fixture.now)
        .await
        .expect_err("disagreeing snapshots must not reconcile");
    let upload_error = fixture
        .executor()?
        .upload(prepared.task_id, fixture.now, JitterSample::default())
        .await
        .expect_err("disagreeing snapshots must not upload");

    // Then: both report AttemptMismatch without touching the worker.
    assert!(matches!(
        reconcile_error,
        videnoa_controller::recovery::RecoveryError::Lifecycle(
            videnoa_controller::lifecycle::LifecycleError::AttemptMismatch
        )
    ));
    assert!(matches!(
        upload_error,
        TransferError::Lifecycle(videnoa_controller::lifecycle::LifecycleError::AttemptMismatch)
    ));
    assert_eq!(server.counters().await.get(Route::Health), 0);
    assert_eq!(server.counters().await.get(Route::Upload), 0);
    Ok(())
}

fn reconciler(fixture: &Fixture) -> TestResult<Reconciler> {
    Ok(Reconciler::new(
        fixture.store.clone(),
        RecoveryConfig::new(
            fixture.paths.clone(),
            RemoteTimeouts::new(
                Duration::from_secs(1),
                Duration::from_secs(3),
                Duration::from_secs(1),
            )?,
            PayloadLimits::new(1024 * 1024, 4096)?,
            Duration::from_secs(1),
            Duration::from_secs(4),
            3,
        ),
        ShutdownCoordinator::new(),
    ))
}
