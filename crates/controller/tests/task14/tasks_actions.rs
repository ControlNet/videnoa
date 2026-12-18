use axum::http::StatusCode;
use serde_json::json;
use tower::ServiceExt;
use videnoa_controller::domain::RemoteJobId;

use super::retry_support::{create_processing_failure, retry_job, retry_remote};
use super::support::{json_body, Fixture, TestResult};
use super::task_support::{
    create_api_task, create_online_retry_worker, install_post_update_corruption,
};

pub async fn create_and_cancel_task(fixture: &Fixture) -> TestResult {
    let task_id = create_api_task(fixture, "task-14-cancel").await?;
    let cancelled = fixture
        .router
        .clone()
        .oneshot(Fixture::request(
            "POST",
            &format!("/api/tasks/{task_id}/cancel"),
            Some(&json!({"version": 0})),
        )?)
        .await?;
    assert_eq!(cancelled.status(), StatusCode::OK);
    assert_eq!(json_body(cancelled).await?["status"], "cancelled");
    Ok(())
}

#[tokio::test]
async fn cancellation_response_does_not_depend_on_post_commit_reload() -> TestResult {
    // Given: a queued task whose row becomes unreadable only after an update commits.
    let fixture = Fixture::new().await?;
    let task_id = create_api_task(&fixture, "task-14-cancel-post-commit").await?;
    install_post_update_corruption(&fixture).await?;

    // When: cancellation commits successfully.
    let cancelled = fixture
        .router
        .clone()
        .oneshot(Fixture::request(
            "POST",
            &format!("/api/tasks/{task_id}/cancel"),
            Some(&json!({"version": 0})),
        )?)
        .await?;

    // Then: the response reports committed success without a fallible reload.
    assert_eq!(cancelled.status(), StatusCode::OK);
    assert_eq!(json_body(cancelled).await?["status"], "cancelled");
    Ok(())
}

#[tokio::test]
async fn processing_retry_response_does_not_depend_on_post_commit_reload() -> TestResult {
    // Given: a retryable processing failure whose row becomes unreadable after retry commits.
    let fixture = Fixture::new().await?;
    let remote_job_id = RemoteJobId::random();
    let remote = retry_remote(Ok(retry_job(remote_job_id))).await?;
    let worker_id = create_online_retry_worker(&fixture, remote.address).await?;
    let task_id = create_processing_failure(&fixture, worker_id, remote_job_id).await?;
    let failed = fixture.store.task(task_id).await?.ok_or("task missing")?;
    install_post_update_corruption(&fixture).await?;

    // When: the requeue commits successfully.
    let retried = fixture
        .router
        .clone()
        .oneshot(Fixture::request(
            "POST",
            &format!("/api/tasks/{task_id}/retry"),
            Some(&json!({"version": failed.version})),
        )?)
        .await?;

    // Then: the response reports committed success without a fallible reload.
    assert_eq!(retried.status(), StatusCode::OK);
    assert_eq!(json_body(retried).await?["status"], "queued");
    remote.server.abort();
    Ok(())
}

#[derive(Clone)]
enum SubmissionLookupReply {
    NotFound,
    Job { status: &'static str },
}

/// A Worker for discard tests. It counts deletes of task folders and, when
/// `cancels_keys`, serves `DELETE /api/jobs/by-idempotency-key/{key}` like a
/// current Worker and counts those; otherwise it routes only the `GET`, as
/// Workers up to v0.1.12 do.
async fn discard_mock_worker(
    protocol: Option<u32>,
    remote_job_id: RemoteJobId,
    lookup: SubmissionLookupReply,
    cancels_keys: bool,
) -> TestResult<(
    std::net::SocketAddr,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<Result<(), std::io::Error>>,
)> {
    use std::net::Ipv4Addr;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    use axum::response::IntoResponse;
    use axum::routing::{delete, get};
    use axum::{Json, Router};

    let workspace_deletes = Arc::new(AtomicUsize::new(0));
    let workspace_delete_count = Arc::clone(&workspace_deletes);
    let key_cancels = Arc::new(AtomicUsize::new(0));
    let key_cancel_count = Arc::clone(&key_cancels);
    let health = match protocol {
        Some(version) => json!({"status": "ok", "protocol": version}),
        None => json!({"status": "ok"}),
    };
    let job_status = match lookup {
        SubmissionLookupReply::NotFound => None,
        SubmissionLookupReply::Job { status } => Some(status),
    };
    let receipt = move |status: &str| {
        Json(json!({
            "id": remote_job_id,
            "status": status,
            "created_at": "2026-09-03T00:00:00Z"
        }))
    };
    let mut key_route = get(move || async move {
        match job_status {
            Some(status) => (StatusCode::OK, receipt(status)).into_response(),
            None => (
                StatusCode::NOT_FOUND,
                Json(json!({
                    "error": "job not found",
                    "code": "job_not_found"
                })),
            )
                .into_response(),
        }
    });
    if cancels_keys {
        key_route = key_route.delete(move || async move {
            key_cancel_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match job_status {
                Some(status) => (StatusCode::OK, receipt(status)).into_response(),
                None => StatusCode::NO_CONTENT.into_response(),
            }
        });
    }
    let app = Router::new()
        .route("/api/health", get(move || async move { Json(health) }))
        .route("/api/jobs/by-idempotency-key/{key}", key_route)
        .route(
            "/api/jobs/{id}",
            get(move || async move {
                match job_status {
                    Some(status) => {
                        let mut job = retry_job(remote_job_id);
                        job["status"] = json!(status);
                        Json(job).into_response()
                    }
                    None => StatusCode::NOT_FOUND.into_response(),
                }
            }),
        )
        .route(
            "/api/files/{task_id}",
            delete(move || async move {
                workspace_delete_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                StatusCode::NO_CONTENT
            }),
        );
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    Ok((address, workspace_deletes, key_cancels, server))
}

async fn create_submitting_failure_without_job_id(
    fixture: &Fixture,
    worker_id: videnoa_controller::domain::WorkerId,
    key: &str,
) -> TestResult<videnoa_controller::domain::TaskId> {
    use videnoa_controller::domain::{AttemptId, RemotePath, SubmissionKey};
    use videnoa_controller::lifecycle::{
        AdvanceCommand, LifecycleFailure, LifecycleService, RemoteAmbiguityStage, ReserveCommand,
        UploadEvidence,
    };

    let task_id = create_api_task(fixture, key).await?;
    let service = LifecycleService::new(fixture.store.clone());
    let attempt_id = AttemptId::random();
    let now = chrono::Utc::now();
    service
        .reserve(&ReserveCommand {
            task_id,
            expected_task_version: 0,
            worker_id,
            attempt_id,
            submission_key: SubmissionKey::random(),
            reserved_at: now,
        })
        .await?;
    for command in [
        AdvanceCommand::StartUpload,
        AdvanceCommand::FinishUpload(UploadEvidence {
            remote_input_path: RemotePath::new("task/input.mkv"),
            remote_output_path: RemotePath::new("task/output.mp4"),
        }),
        AdvanceCommand::StartSubmission,
    ] {
        let task = fixture.store.task(task_id).await?.ok_or("task missing")?;
        let attempt = fixture
            .store
            .attempt(attempt_id)
            .await?
            .ok_or("attempt missing")?;
        service.advance(&task, &attempt, command, now).await?;
    }
    let task = fixture.store.task(task_id).await?.ok_or("task missing")?;
    let attempt = fixture
        .store
        .attempt(attempt_id)
        .await?
        .ok_or("attempt missing")?;
    service
        .fail(
            &task,
            Some(&attempt),
            LifecycleFailure::remote_state_ambiguous(
                RemoteAmbiguityStage::Submission,
                "ambiguous submission without job id",
            ),
            now,
        )
        .await?;
    Ok(task_id)
}

#[tokio::test]
async fn discard_after_submission_start_keeps_folder_when_key_lookup_finds_active_job() -> TestResult
{
    let fixture = Fixture::new().await?;
    let (address, deletes, key_cancels, server) = discard_mock_worker(
        Some(2),
        RemoteJobId::random(),
        SubmissionLookupReply::Job { status: "running" },
        true,
    )
    .await?;
    let worker_id = create_online_retry_worker(&fixture, address).await?;
    let task_id =
        create_submitting_failure_without_job_id(&fixture, worker_id, "f32-active").await?;
    let failed = fixture.store.task(task_id).await?.ok_or("task missing")?;

    let response = fixture
        .router
        .clone()
        .oneshot(Fixture::request(
            "POST",
            &format!("/api/tasks/{task_id}/discard"),
            Some(&json!({"version": failed.version})),
        )?)
        .await?;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await?["worker_folder_deleted"], false);
    assert_eq!(deletes.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(key_cancels.load(std::sync::atomic::Ordering::SeqCst), 1);
    server.abort();
    Ok(())
}

#[tokio::test]
async fn discard_after_submission_start_deletes_folder_on_not_found_or_terminal_job() -> TestResult
{
    // A Worker up to v0.1.12 answers the key cancel with 405 and is asked
    // with the lookup instead.
    for (label, reply, cancels_keys) in [
        ("not-found", SubmissionLookupReply::NotFound, true),
        (
            "terminal",
            SubmissionLookupReply::Job {
                status: "cancelled",
            },
            true,
        ),
        ("legacy-not-found", SubmissionLookupReply::NotFound, false),
    ] {
        let fixture = Fixture::new().await?;
        let (address, deletes, key_cancels, server) =
            discard_mock_worker(Some(2), RemoteJobId::random(), reply, cancels_keys).await?;
        let worker_id = create_online_retry_worker(&fixture, address).await?;
        let task_id = create_submitting_failure_without_job_id(&fixture, worker_id, label).await?;
        let failed = fixture.store.task(task_id).await?.ok_or("task missing")?;

        let response = fixture
            .router
            .clone()
            .oneshot(Fixture::request(
                "POST",
                &format!("/api/tasks/{task_id}/discard"),
                Some(&json!({"version": failed.version})),
            )?)
            .await?;

        assert_eq!(response.status(), StatusCode::OK, "{label}");
        assert_eq!(
            json_body(response).await?["worker_folder_deleted"],
            true,
            "{label}"
        );
        assert_eq!(
            deletes.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "{label}"
        );
        assert_eq!(
            key_cancels.load(std::sync::atomic::Ordering::SeqCst),
            usize::from(cancels_keys),
            "{label}"
        );
        server.abort();
    }
    Ok(())
}

#[tokio::test]
async fn discard_after_submission_start_keeps_folder_on_protocol_1_worker() -> TestResult {
    let fixture = Fixture::new().await?;
    let (address, deletes, key_cancels, server) = discard_mock_worker(
        None,
        RemoteJobId::random(),
        SubmissionLookupReply::NotFound,
        true,
    )
    .await?;
    let worker_id = create_online_retry_worker(&fixture, address).await?;
    let task_id = create_submitting_failure_without_job_id(&fixture, worker_id, "f32-v1").await?;
    let failed = fixture.store.task(task_id).await?.ok_or("task missing")?;

    let response = fixture
        .router
        .clone()
        .oneshot(Fixture::request(
            "POST",
            &format!("/api/tasks/{task_id}/discard"),
            Some(&json!({"version": failed.version})),
        )?)
        .await?;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await?["worker_folder_deleted"], false);
    assert_eq!(deletes.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(key_cancels.load(std::sync::atomic::Ordering::SeqCst), 0);
    let discarded = fixture.store.task(task_id).await?.ok_or("task missing")?;
    assert!(discarded.discarded_worker_folder_pending);
    server.abort();
    Ok(())
}

fn retention(fixture: &Fixture) -> TestResult<videnoa_controller::tasks::HistoryRetention> {
    Ok(videnoa_controller::tasks::HistoryRetention::new(
        fixture.store.clone(),
        fixture.paths.clone(),
        videnoa_controller::config::HistoryConfig {
            retention_days: std::num::NonZeroU32::new(30),
        },
        fixture.scheduler.runtime_settings().clone(),
        videnoa_controller::remote::PayloadLimits::new(1024 * 1024, 4096)?,
    ))
}

/// A time past the 30-day retention of every task created now.
fn after_retention() -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now() + chrono::TimeDelta::days(31)
}

async fn set_worker_online(
    fixture: &Fixture,
    worker_id: videnoa_controller::domain::WorkerId,
    online: bool,
) -> TestResult {
    sqlx::query("UPDATE workers SET online = ? WHERE id = ?")
        .bind(online)
        .bind(worker_id.to_string())
        .execute(fixture.store.database().pool())
        .await?;
    Ok(())
}

async fn discard_task(
    fixture: &Fixture,
    task_id: videnoa_controller::domain::TaskId,
) -> TestResult<serde_json::Value> {
    let failed = fixture.store.task(task_id).await?.ok_or("task missing")?;
    let response = fixture
        .router
        .clone()
        .oneshot(Fixture::request(
            "POST",
            &format!("/api/tasks/{task_id}/discard"),
            Some(&json!({"version": failed.version})),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    json_body(response).await
}

#[tokio::test]
async fn retention_keeps_a_discarded_task_until_its_worker_folder_is_deleted() -> TestResult {
    // Given: a failed task discarded while its Worker was offline.
    let fixture = Fixture::new().await?;
    let (address, deletes, key_cancels, server) = discard_mock_worker(
        Some(2),
        RemoteJobId::random(),
        SubmissionLookupReply::NotFound,
        true,
    )
    .await?;
    let worker_id = create_online_retry_worker(&fixture, address).await?;
    let task_id =
        create_submitting_failure_without_job_id(&fixture, worker_id, "retain-offline").await?;
    set_worker_online(&fixture, worker_id, false).await?;
    let discarded = discard_task(&fixture, task_id).await?;
    assert_eq!(discarded["worker_folder_deleted"], false);
    let task = fixture.store.task(task_id).await?.ok_or("task missing")?;
    assert!(task.discarded_worker_folder_pending);

    // When: retention sweeps after the task expired, with the Worker still offline.
    let sweep = retention(&fixture)?.sweep(after_retention()).await?;

    // Then: the task and its attempt stay, and nothing can purge it directly.
    assert_eq!(sweep.purged_tasks, 0);
    assert!(fixture.store.current_attempt(task_id).await?.is_some());
    assert!(
        !fixture
            .store
            .purge_finished_task(task_id, task.version)
            .await?
    );
    assert!(fixture.store.task(task_id).await?.is_some());
    assert_eq!(deletes.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(key_cancels.load(std::sync::atomic::Ordering::SeqCst), 0);

    // When: the Worker is back and the next sweep runs.
    set_worker_online(&fixture, worker_id, true).await?;
    let sweep = retention(&fixture)?.sweep(after_retention()).await?;

    // Then: the sweep fences the key, deletes the folder and purges the task.
    assert_eq!(sweep.purged_tasks, 1);
    assert_eq!(key_cancels.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(deletes.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(fixture.store.task(task_id).await?.is_none());
    assert!(fixture.store.current_attempt(task_id).await?.is_none());
    server.abort();
    Ok(())
}

#[tokio::test]
async fn deleting_the_worker_releases_its_discarded_tasks_to_retention() -> TestResult {
    // Given: a task discarded while its Worker was offline, kept by retention.
    let fixture = Fixture::new().await?;
    // A Worker up to v0.1.12, which keeps no record of the key.
    let (address, deletes, _key_cancels, server) = discard_mock_worker(
        Some(2),
        RemoteJobId::random(),
        SubmissionLookupReply::NotFound,
        false,
    )
    .await?;
    let worker_id = create_online_retry_worker(&fixture, address).await?;
    let task_id =
        create_submitting_failure_without_job_id(&fixture, worker_id, "retain-deleted").await?;
    set_worker_online(&fixture, worker_id, false).await?;
    discard_task(&fixture, task_id).await?;
    assert_eq!(
        retention(&fixture)?
            .sweep(after_retention())
            .await?
            .purged_tasks,
        0
    );

    // When: the Worker is deleted from the Controller.
    let worker = fixture
        .store
        .worker(worker_id)
        .await?
        .ok_or("worker missing")?;
    assert_eq!(
        fixture
            .store
            .delete_worker(worker_id, worker.version)
            .await?,
        videnoa_controller::persistence::WorkerDeleteOutcome::Deleted
    );

    // Then: the task no longer waits for the folder, and the next sweep purges it.
    let task = fixture.store.task(task_id).await?.ok_or("task missing")?;
    assert!(!task.discarded_worker_folder_pending);
    assert_eq!(
        retention(&fixture)?
            .sweep(after_retention())
            .await?
            .purged_tasks,
        1
    );
    assert!(fixture.store.task(task_id).await?.is_none());
    assert_eq!(deletes.load(std::sync::atomic::Ordering::SeqCst), 0);
    server.abort();
    Ok(())
}

#[tokio::test]
async fn a_task_discarded_with_its_folder_deleted_is_purged_normally() -> TestResult {
    // Given: a task discarded while its Worker was online.
    let fixture = Fixture::new().await?;
    let (address, deletes, key_cancels, server) = discard_mock_worker(
        Some(2),
        RemoteJobId::random(),
        SubmissionLookupReply::NotFound,
        true,
    )
    .await?;
    let worker_id = create_online_retry_worker(&fixture, address).await?;
    let task_id =
        create_submitting_failure_without_job_id(&fixture, worker_id, "retain-online").await?;
    let discarded = discard_task(&fixture, task_id).await?;

    // Then: the folder is deleted at once and nothing is left pending.
    assert_eq!(discarded["worker_folder_deleted"], true);
    assert_eq!(key_cancels.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(deletes.load(std::sync::atomic::Ordering::SeqCst), 1);
    let task = fixture.store.task(task_id).await?.ok_or("task missing")?;
    assert!(!task.discarded_worker_folder_pending);

    // When: retention sweeps before and after the task expired.
    let early = retention(&fixture)?.sweep(chrono::Utc::now()).await?;
    let late = retention(&fixture)?.sweep(after_retention()).await?;

    // Then: it is purged only once expired, without another folder delete.
    assert_eq!(early.purged_tasks, 0);
    assert_eq!(late.purged_tasks, 1);
    assert!(fixture.store.task(task_id).await?.is_none());
    assert_eq!(deletes.load(std::sync::atomic::Ordering::SeqCst), 1);
    server.abort();
    Ok(())
}
