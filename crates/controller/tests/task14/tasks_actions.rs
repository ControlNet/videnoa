use axum::http::StatusCode;
use serde_json::json;
use tower::ServiceExt;
use videnoa_controller::domain::RemoteJobId;

use super::retry_support::{create_processing_failure, retry_job, retry_remote};
use super::support::{json_body, Fixture, TestResult};
use super::task_support::{
    create_api_task, create_online_retry_worker, create_online_worker,
    install_post_update_corruption,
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
type DiscardMockWorker = (
    std::net::SocketAddr,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<Result<(), std::io::Error>>,
);

async fn discard_mock_worker(
    protocol: Option<u32>,
    remote_job_id: RemoteJobId,
    lookup: SubmissionLookupReply,
    cancels_keys: bool,
) -> TestResult<DiscardMockWorker> {
    discard_mock_worker_with_delete_gate(protocol, remote_job_id, lookup, cancels_keys, None).await
}

/// A Worker for Discard; with `delete_gate`, each folder delete is counted,
/// then waits for one permit of the gate before it answers.
async fn discard_mock_worker_with_delete_gate(
    protocol: Option<u32>,
    remote_job_id: RemoteJobId,
    lookup: SubmissionLookupReply,
    cancels_keys: bool,
    delete_gate: Option<std::sync::Arc<tokio::sync::Semaphore>>,
) -> TestResult<DiscardMockWorker> {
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
            delete(move || {
                let gate = delete_gate.clone();
                async move {
                    workspace_delete_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if let Some(gate) = gate {
                        if let Ok(permit) = gate.acquire().await {
                            permit.forget();
                        }
                    }
                    StatusCode::NO_CONTENT
                }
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
    let task_id = create_api_task(fixture, key).await?;
    fail_during_submission(fixture, task_id, worker_id).await?;
    Ok(task_id)
}

/// Fails a queued task on `worker_id` after its submission started, before
/// any job id was known.
async fn fail_during_submission(
    fixture: &Fixture,
    task_id: videnoa_controller::domain::TaskId,
    worker_id: videnoa_controller::domain::WorkerId,
) -> TestResult {
    use videnoa_controller::domain::{AttemptId, RemotePath, SubmissionKey};
    use videnoa_controller::lifecycle::{
        AdvanceCommand, LifecycleFailure, LifecycleService, RemoteAmbiguityStage, ReserveCommand,
        UploadEvidence,
    };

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
    Ok(())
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

#[cfg(unix)]
#[tokio::test]
async fn discard_reports_temporary_files_it_could_not_delete() -> TestResult {
    // Given: a failed task whose temporary folder on the Controller cannot be
    // removed, because a link stands where the folder should be.
    let fixture = Fixture::new().await?;
    let (address, _deletes, _key_cancels, server) = discard_mock_worker(
        Some(2),
        RemoteJobId::random(),
        SubmissionLookupReply::NotFound,
        true,
    )
    .await?;
    let worker_id = create_online_retry_worker(&fixture, address).await?;
    let task_id =
        create_submitting_failure_without_job_id(&fixture, worker_id, "local-kept").await?;
    let workspace = fixture.workspace.join("data").join(task_id.to_string());
    if workspace.exists() {
        std::fs::remove_dir_all(&workspace)?;
    }
    let elsewhere = fixture.workspace.join("elsewhere");
    std::fs::create_dir(&elsewhere)?;
    std::os::unix::fs::symlink(&elsewhere, &workspace)?;

    // When: the operator discards it.
    let discarded = discard_task(&fixture, task_id).await?;

    // Then: the response says the temporary files were not deleted, while the
    // Worker folder still was.
    assert_eq!(discarded["local_workspace_deleted"], false);
    assert_eq!(discarded["worker_folder_deleted"], true);
    assert!(std::fs::symlink_metadata(&workspace).is_ok());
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
    assert_eq!(discarded["local_workspace_deleted"], true);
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

/// Inserts a queued task whose id sorts as `rank` does, so tests can order
/// tasks the way retention visits them.
async fn insert_ranked_task(
    fixture: &Fixture,
    rank: u128,
) -> TestResult<videnoa_controller::domain::TaskId> {
    use videnoa_controller::domain::{
        InputExtension, InputPath, OutputExtension, OutputPath, TaskCreateRequest, TaskId,
        TaskSource, WorkflowName,
    };
    use videnoa_controller::persistence::{InputContentIdentity, InputIdentity, NewTask};

    let id = TaskId::from_uuid(uuid::Uuid::from_u128(rank));
    let now = chrono::Utc::now();
    fixture
        .store
        .insert_task(&NewTask {
            id,
            request: TaskCreateRequest {
                input_path: InputPath::new(format!("/input/{id}.mkv")),
                output_path: OutputPath::new(format!("/output/{id}.mp4")),
                workflow: WorkflowName::new("anime-upscale"),
                priority: 0,
                source: TaskSource::Api,
                source_reference: None,
            },
            input_extension: InputExtension::new("mkv"),
            output_extension: OutputExtension::new("mp4"),
            input_size: 4_096,
            input_mtime: now,
            input_identity: InputIdentity::new([1; 16]),
            input_content_identity: InputContentIdentity::new([2; 16]),
            created_at: now,
        })
        .await?;
    Ok(id)
}

/// Fails a task, ranked as `rank`, on `worker_id` during its submission and
/// discards it as Discard does when it cannot delete the Worker folder. It
/// skips the HTTP route, which takes about 0.6 s a call in debug builds.
async fn discard_ranked_failure(
    fixture: &Fixture,
    worker_id: videnoa_controller::domain::WorkerId,
    rank: u128,
) -> TestResult<videnoa_controller::domain::TaskId> {
    let task_id = insert_ranked_task(fixture, rank).await?;
    fail_during_submission(fixture, task_id, worker_id).await?;
    let failed = fixture.store.task(task_id).await?.ok_or("task missing")?;
    videnoa_controller::lifecycle::LifecycleService::new(fixture.store.clone())
        .discard(&failed, chrono::Utc::now())
        .await?;
    let discarded = fixture.store.task(task_id).await?.ok_or("task missing")?;
    assert!(discarded.discarded_worker_folder_pending);
    Ok(task_id)
}

/// A Worker whose discarded task sorts after every other and still has its
/// folder. Returns the task, the Worker's folder delete count and its server.
async fn idle_worker_with_last_pending_task(
    fixture: &Fixture,
) -> TestResult<(
    videnoa_controller::domain::TaskId,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<Result<(), std::io::Error>>,
)> {
    let (address, deletes, _key_cancels, server) = discard_mock_worker(
        Some(2),
        RemoteJobId::random(),
        SubmissionLookupReply::NotFound,
        true,
    )
    .await?;
    let worker_id =
        create_online_worker(fixture, address, "idle-worker", &["anime-upscale"]).await?;
    let task_id = discard_ranked_failure(fixture, worker_id, u128::MAX).await?;
    Ok((task_id, deletes, server))
}

#[tokio::test]
async fn retention_resumes_folder_cleanup_where_the_last_sweep_ran_out() -> TestResult {
    use std::sync::atomic::Ordering::SeqCst;
    use videnoa_controller::tasks::FOLDER_CLEANUPS_PER_SWEEP;

    // Given: more discarded tasks than one sweep tries, whose running jobs
    // keep their folders, ahead of a task whose folder can go.
    let fixture = Fixture::new().await?;
    let (busy_address, _, busy_cancels, busy_server) = discard_mock_worker(
        Some(2),
        RemoteJobId::random(),
        SubmissionLookupReply::Job { status: "running" },
        true,
    )
    .await?;
    let busy =
        create_online_worker(&fixture, busy_address, "busy-worker", &["anime-upscale"]).await?;
    for rank in 1..=FOLDER_CLEANUPS_PER_SWEEP + 1 {
        discard_ranked_failure(&fixture, busy, u128::try_from(rank)?).await?;
    }
    let (last, idle_deletes, idle_server) = idle_worker_with_last_pending_task(&fixture).await?;
    let retention = retention(&fixture)?;

    // When: the first sweep runs out of folder deletions on the busy Worker.
    let first = retention.sweep(after_retention()).await?;

    // Then: it tried exactly its budget there and never reached the last task.
    assert_eq!(first.purged_tasks, 0);
    assert_eq!(busy_cancels.load(SeqCst), FOLDER_CLEANUPS_PER_SWEEP);
    assert_eq!(idle_deletes.load(SeqCst), 0);

    // When: the next sweep runs.
    let second = retention.sweep(after_retention()).await?;

    // Then: it goes on after the tasks already tried and frees the last one.
    assert_eq!(second.purged_tasks, 1);
    assert_eq!(idle_deletes.load(SeqCst), 1);
    assert!(fixture.store.task(last).await?.is_none());
    busy_server.abort();
    idle_server.abort();
    Ok(())
}

#[tokio::test]
async fn a_protocol_1_worker_does_not_use_up_the_folder_cleanups_of_a_sweep() -> TestResult {
    use std::sync::atomic::Ordering::SeqCst;
    use videnoa_controller::tasks::FOLDER_CLEANUPS_PER_SWEEP;

    // Given: more discarded submissions than one sweep tries on a protocol-1
    // Worker, which cannot fence keys, ahead of a task whose folder can go.
    let fixture = Fixture::new().await?;
    let (old_address, old_deletes, _, old_server) = discard_mock_worker(
        None,
        RemoteJobId::random(),
        SubmissionLookupReply::NotFound,
        true,
    )
    .await?;
    let old = create_online_worker(&fixture, old_address, "old-worker", &["anime-upscale"]).await?;
    for rank in 1..=FOLDER_CLEANUPS_PER_SWEEP + 1 {
        discard_ranked_failure(&fixture, old, u128::try_from(rank)?).await?;
    }
    let (last, idle_deletes, idle_server) = idle_worker_with_last_pending_task(&fixture).await?;

    // When: one sweep runs.
    let sweep = retention(&fixture)?.sweep(after_retention()).await?;

    // Then: the old Worker cost it one try, and the last task's folder went.
    assert_eq!(sweep.purged_tasks, 1);
    assert_eq!(idle_deletes.load(SeqCst), 1);
    assert_eq!(old_deletes.load(SeqCst), 0);
    assert!(fixture.store.task(last).await?.is_none());
    old_server.abort();
    idle_server.abort();
    Ok(())
}

#[tokio::test]
async fn shutdown_ends_a_sweep_waiting_on_a_silent_worker() -> TestResult {
    use std::time::Duration;

    // Given: a discarded task whose Worker accepts connections but never answers.
    let fixture = Fixture::new().await?;
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let address = listener.local_addr()?;
    let silent = axum::Router::new().fallback(std::future::pending::<StatusCode>);
    let server = tokio::spawn(async move { axum::serve(listener, silent).await });
    let worker_id = create_online_retry_worker(&fixture, address).await?;
    let task_id =
        create_submitting_failure_without_job_id(&fixture, worker_id, "retain-silent").await?;
    set_worker_online(&fixture, worker_id, false).await?;
    discard_task(&fixture, task_id).await?;
    set_worker_online(&fixture, worker_id, true).await?;

    // When: the Controller shuts down while a sweep waits on that Worker,
    // well before the 10-second health timeout.
    let shutdown = tokio_util::sync::CancellationToken::new();
    let cancel = shutdown.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel.cancel();
    });
    let retention = retention(&fixture)?;
    let sweep = tokio::time::timeout(
        Duration::from_secs(3),
        retention.sweep_until(after_retention(), &shutdown),
    )
    .await??;

    // Then: the sweep ends at once and the task still waits for its folder.
    assert_eq!(sweep.purged_tasks, 0);
    let task = fixture.store.task(task_id).await?.ok_or("task missing")?;
    assert!(task.discarded_worker_folder_pending);
    server.abort();
    Ok(())
}

#[tokio::test]
async fn retention_clears_a_pending_flag_no_worker_can_act_on() -> TestResult {
    for (label, detach) in [
        (
            "worker",
            "UPDATE task_attempts SET worker_id = NULL WHERE task_id = ?",
        ),
        ("attempt", "DELETE FROM task_attempts WHERE task_id = ?"),
    ] {
        // Given: a discarded task left waiting for a folder although its
        // attempt has no Worker, or there is no attempt.
        let fixture = Fixture::new().await?;
        let (address, deletes, _, server) = discard_mock_worker(
            Some(2),
            RemoteJobId::random(),
            SubmissionLookupReply::NotFound,
            true,
        )
        .await?;
        let worker_id = create_online_retry_worker(&fixture, address).await?;
        let task_id = create_submitting_failure_without_job_id(&fixture, worker_id, label).await?;
        discard_task(&fixture, task_id).await?;
        let pool = fixture.store.database().pool();
        sqlx::query("UPDATE tasks SET discarded_worker_folder_pending = 1 WHERE id = ?")
            .bind(task_id.to_string())
            .execute(pool)
            .await?;
        sqlx::query(detach)
            .bind(task_id.to_string())
            .execute(pool)
            .await?;

        // When: retention sweeps after the task expired.
        let sweep = retention(&fixture)?.sweep(after_retention()).await?;

        // Then: it clears the flag and purges the task without asking a Worker.
        assert_eq!(sweep.purged_tasks, 1, "{label}");
        assert!(fixture.store.task(task_id).await?.is_none(), "{label}");
        assert_eq!(
            deletes.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "{label}"
        );
        server.abort();
    }
    Ok(())
}

/// A protocol-2 Worker that fences keys and deletes every task folder, but
/// answers the first `failures` deletions of `failing`'s with 500. Returns its
/// address, the folders it was asked to delete, in order, and its server.
async fn worker_failing_one_folder(
    failing: videnoa_controller::domain::TaskId,
    failures: usize,
) -> TestResult<(
    std::net::SocketAddr,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    tokio::task::JoinHandle<Result<(), std::io::Error>>,
)> {
    use axum::extract::Path;
    use axum::routing::{delete, get};
    use axum::{Json, Router};

    let requested = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = std::sync::Arc::clone(&requested);
    let app = Router::new()
        .route(
            "/api/health",
            get(|| async { Json(json!({"status": "ok", "protocol": 2})) }),
        )
        .route(
            "/api/jobs/by-idempotency-key/{key}",
            delete(|| async { StatusCode::NO_CONTENT }),
        )
        .route(
            "/api/files/{task_id}",
            delete(move |Path(task_id): Path<String>| {
                let record = std::sync::Arc::clone(&record);
                async move {
                    let mut requested = record
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let failing = failing.to_string();
                    let failed = task_id == failing
                        && requested.iter().filter(|id| **id == failing).count() < failures;
                    requested.push(task_id);
                    if failed {
                        StatusCode::INTERNAL_SERVER_ERROR
                    } else {
                        StatusCode::NO_CONTENT
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    Ok((address, requested, server))
}

#[tokio::test]
async fn a_folder_that_keeps_failing_does_not_hold_up_later_folders_on_its_worker() -> TestResult {
    // Given: two discarded tasks on one Worker, whose first folder deletion
    // always fails with a server error.
    let fixture = Fixture::new().await?;
    let first = videnoa_controller::domain::TaskId::from_uuid(uuid::Uuid::from_u128(1));
    let (address, requested, server) = worker_failing_one_folder(first, usize::MAX).await?;
    let worker_id = create_online_retry_worker(&fixture, address).await?;
    assert_eq!(discard_ranked_failure(&fixture, worker_id, 1).await?, first);
    let second = discard_ranked_failure(&fixture, worker_id, 2).await?;
    let retention = retention(&fixture)?;
    let deletes = || {
        requested
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    };

    // When: the first sweep fails on the first folder.
    let sweep = retention.sweep(after_retention()).await?;

    // Then: it leaves the Worker's other folder for later.
    assert_eq!(sweep.purged_tasks, 0);
    assert_eq!(deletes(), [first.to_string()]);

    // When: the next sweep runs.
    let sweep = retention.sweep(after_retention()).await?;

    // Then: it starts after the failing folder, and frees the second task.
    assert_eq!(sweep.purged_tasks, 1);
    assert_eq!(deletes(), [first.to_string(), second.to_string()]);
    assert!(fixture.store.task(second).await?.is_none());

    // When: a third sweep runs.
    let sweep = retention.sweep(after_retention()).await?;

    // Then: the failing folder is tried again.
    assert_eq!(sweep.purged_tasks, 0);
    assert_eq!(
        deletes(),
        [first.to_string(), second.to_string(), first.to_string()]
    );
    assert!(fixture.store.task(first).await?.is_some());
    server.abort();
    Ok(())
}

#[tokio::test]
async fn a_retryable_failure_whose_worker_was_deleted_is_purged_by_retention() -> TestResult {
    // Given: a processing failure that Retry could resume, on a Worker that
    // is then deleted.
    let fixture = Fixture::new().await?;
    let (address, _, _, server) = discard_mock_worker(
        Some(2),
        RemoteJobId::random(),
        SubmissionLookupReply::NotFound,
        true,
    )
    .await?;
    let worker_id = create_online_retry_worker(&fixture, address).await?;
    let task_id = create_processing_failure(&fixture, worker_id, RemoteJobId::random()).await?;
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
    let task = fixture.store.task(task_id).await?.ok_or("task missing")?;
    assert!(task.worker_id.is_none());

    // When: retention sweeps after the task expired.
    let sweep = retention(&fixture)?.sweep(after_retention()).await?;

    // Then: nothing can retry it any more, so it is purged.
    assert_eq!(sweep.purged_tasks, 1);
    assert!(fixture.store.task(task_id).await?.is_none());
    server.abort();
    Ok(())
}

#[tokio::test]
async fn discard_keeps_the_folder_pending_while_an_upload_of_the_task_is_running() -> TestResult {
    // Given: a failed task whose upload is still running, which may create
    // its Worker folder again after Discard deletes it.
    let fixture = Fixture::new().await?;
    let (address, deletes, _, server) = discard_mock_worker(
        Some(2),
        RemoteJobId::random(),
        SubmissionLookupReply::NotFound,
        true,
    )
    .await?;
    let worker_id = create_online_retry_worker(&fixture, address).await?;
    let task_id =
        create_submitting_failure_without_job_id(&fixture, worker_id, "discard-uploading").await?;
    let upload = fixture
        .scheduler
        .transfers()
        .try_upload(worker_id, task_id)
        .ok_or("upload permit taken")?;

    // When: the task is discarded.
    discard_task(&fixture, task_id).await?;

    // Then: the folder is deleted, but retention still checks it later.
    assert_eq!(deletes.load(std::sync::atomic::Ordering::SeqCst), 1);
    let task = fixture.store.task(task_id).await?.ok_or("task missing")?;
    assert!(task.discarded_worker_folder_pending);
    drop(upload);
    server.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn discard_keeps_the_folder_pending_when_an_upload_ends_during_the_folder_delete(
) -> TestResult {
    // Given: a failed task whose upload is still running, on a Worker that
    // holds each folder delete until released.
    let fixture = Fixture::new().await?;
    let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    let (address, deletes, _, server) = discard_mock_worker_with_delete_gate(
        Some(2),
        RemoteJobId::random(),
        SubmissionLookupReply::NotFound,
        true,
        Some(std::sync::Arc::clone(&gate)),
    )
    .await?;
    let worker_id = create_online_retry_worker(&fixture, address).await?;
    let task_id =
        create_submitting_failure_without_job_id(&fixture, worker_id, "discard-upload-ends")
            .await?;
    let upload = fixture
        .scheduler
        .transfers()
        .try_upload(worker_id, task_id)
        .ok_or("upload permit taken")?;
    let version = fixture
        .store
        .task(task_id)
        .await?
        .ok_or("task missing")?
        .version;
    let discarding = tokio::spawn({
        let router = fixture.router.clone();
        async move {
            let response = router
                .oneshot(Fixture::request(
                    "POST",
                    &format!("/api/tasks/{task_id}/discard"),
                    Some(&json!({"version": version})),
                )?)
                .await?;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(response.status())
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while deletes.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await?;

    // When: the upload ends while the folder is being deleted, after it may
    // have created the folder again.
    drop(upload);
    gate.add_permits(1);
    assert_eq!(discarding.await??, StatusCode::OK);

    // Then: retention still checks the folder later.
    let task = fixture.store.task(task_id).await?.ok_or("task missing")?;
    assert!(task.discarded_worker_folder_pending);
    server.abort();
    Ok(())
}

#[tokio::test]
async fn a_worker_that_recovers_gets_its_failed_folder_tried_while_another_uses_up_every_sweep(
) -> TestResult {
    use videnoa_controller::domain::TaskId;
    use videnoa_controller::tasks::FOLDER_CLEANUPS_PER_SWEEP;

    // Given: a folder whose first deletion fails on one Worker, sorted ahead
    // of more discarded tasks on a busy Worker than one sweep tries, whose
    // running jobs keep their folders.
    let fixture = Fixture::new().await?;
    let failing = TaskId::from_uuid(uuid::Uuid::from_u128(1));
    let (address, requested, server) = worker_failing_one_folder(failing, 1).await?;
    let recovering = create_online_retry_worker(&fixture, address).await?;
    assert_eq!(
        discard_ranked_failure(&fixture, recovering, 1).await?,
        failing
    );
    let (busy_address, _, _, busy_server) = discard_mock_worker(
        Some(2),
        RemoteJobId::random(),
        SubmissionLookupReply::Job { status: "running" },
        true,
    )
    .await?;
    let busy =
        create_online_worker(&fixture, busy_address, "busy-worker", &["anime-upscale"]).await?;
    for rank in 2..=FOLDER_CLEANUPS_PER_SWEEP + 2 {
        discard_ranked_failure(&fixture, busy, u128::try_from(rank)?).await?;
    }
    let retention = retention(&fixture)?;

    // When: three sweeps run, every one running out on the busy Worker.
    for _ in 0..3 {
        retention.sweep(after_retention()).await?;
    }

    // Then: the folder that failed was tried again, and its task went.
    let requested = requested
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(requested, [failing.to_string(), failing.to_string()]);
    assert!(fixture.store.task(failing).await?.is_none());
    server.abort();
    busy_server.abort();
    Ok(())
}
