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

async fn discard_mock_worker(
    protocol: Option<u32>,
    remote_job_id: RemoteJobId,
    lookup: SubmissionLookupReply,
) -> TestResult<(
    std::net::SocketAddr,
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
    let health = match protocol {
        Some(version) => json!({"status": "ok", "protocol": version}),
        None => json!({"status": "ok"}),
    };
    let job_status = match lookup {
        SubmissionLookupReply::NotFound => None,
        SubmissionLookupReply::Job { status } => Some(status),
    };
    let app = Router::new()
        .route("/api/health", get(move || async move { Json(health) }))
        .route(
            "/api/jobs/by-idempotency-key/{key}",
            get(move || async move {
                match job_status {
                    Some(status) => (
                        StatusCode::OK,
                        Json(json!({
                            "id": remote_job_id,
                            "status": status,
                            "created_at": "2026-09-03T00:00:00Z"
                        })),
                    )
                        .into_response(),
                    None => (
                        StatusCode::NOT_FOUND,
                        Json(json!({
                            "error": "job not found",
                            "code": "job_not_found"
                        })),
                    )
                        .into_response(),
                }
            }),
        )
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
    Ok((address, workspace_deletes, server))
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
    let (address, deletes, server) = discard_mock_worker(
        Some(2),
        RemoteJobId::random(),
        SubmissionLookupReply::Job { status: "running" },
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
    server.abort();
    Ok(())
}

#[tokio::test]
async fn discard_after_submission_start_deletes_folder_on_not_found_or_terminal_job() -> TestResult
{
    for (label, reply) in [
        ("not-found", SubmissionLookupReply::NotFound),
        (
            "terminal",
            SubmissionLookupReply::Job {
                status: "cancelled",
            },
        ),
    ] {
        let fixture = Fixture::new().await?;
        let (address, deletes, server) =
            discard_mock_worker(Some(2), RemoteJobId::random(), reply).await?;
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
        server.abort();
    }
    Ok(())
}

#[tokio::test]
async fn discard_after_submission_start_keeps_folder_on_protocol_1_worker() -> TestResult {
    let fixture = Fixture::new().await?;
    let (address, deletes, server) =
        discard_mock_worker(None, RemoteJobId::random(), SubmissionLookupReply::NotFound).await?;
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
    server.abort();
    Ok(())
}
