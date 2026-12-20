use std::fs;
use std::path::PathBuf;

use axum::http::StatusCode;
use serde_json::{json, Value};
use tower::ServiceExt;
use videnoa_controller::domain::{
    FailureCode, FailureStage, RemoteJobId, TaskId, TaskStatus, WorkerId,
};
use videnoa_controller::lifecycle::{
    AdvanceCommand, DownstreamFailure, LifecycleFailure, LifecycleService,
};

use super::retry_support::{advance, create_submitted_task, fail_task, retry_job, retry_remote};
use super::support::{json_body, Fixture, TestResult};
use super::task_support::{create_api_task, create_online_retry_worker};
use super::tasks_actions::create_and_cancel_task;

#[tokio::test]
async fn settings_pause_counts_cancel_and_readiness_are_operational() -> TestResult {
    let fixture = Fixture::new().await?;
    let version = update_runtime_settings(&fixture).await?;
    pause_and_reject_stale_resume(&fixture, version).await?;
    create_and_cancel_task(&fixture).await?;

    let counts = fixture
        .router
        .clone()
        .oneshot(Fixture::request("GET", "/api/status-counts", None)?)
        .await?;
    let counts = json_body(counts).await?;
    assert_eq!(counts["total"], 1);
    assert!(counts["items"].as_array().is_some_and(|items| items
        .iter()
        .any(|item| item == &json!({"status": "cancelled", "count": 1}))));

    let readiness = fixture
        .router
        .clone()
        .oneshot(Fixture::request("GET", "/api/readiness", None)?)
        .await?;
    assert_eq!(readiness.status(), StatusCode::OK);
    let readiness = json_body(readiness).await?;
    assert_eq!(readiness["status"], "ready");
    assert_eq!(readiness["checks"].as_array().map(Vec::len), Some(3));
    Ok(())
}

async fn update_runtime_settings(fixture: &Fixture) -> TestResult<u64> {
    let response = fixture
        .router
        .clone()
        .oneshot(Fixture::request("GET", "/api/settings", None)?)
        .await?;
    let settings = json_body(response).await?;
    let initial = settings["version"]
        .as_u64()
        .ok_or("settings version missing")?;
    assert_eq!(
        settings["paths"]["data_root"],
        json!(fixture.workspace.join("data"))
    );
    assert_eq!(
        settings["paths"]["cache_root"],
        json!(fixture.workspace.join("data"))
    );
    assert_eq!(settings["restart_required"], false);

    let updated = fixture
        .router
        .clone()
        .oneshot(Fixture::request(
            "PUT",
            "/api/settings",
            Some(&settings_update(&settings, 11, 301)),
        )?)
        .await?;
    assert_eq!(updated.status(), StatusCode::OK);
    assert_eq!(json_body(updated).await?["version"], initial + 1);
    assert_eq!(
        fixture.scheduler.runtime_settings().timeout_settings(),
        videnoa_controller::domain::TimeoutSettingsDto {
            health_seconds: 11,
            poll_seconds: 7,
            transfer_seconds: 301,
        }
    );
    assert_eq!(
        fixture.scheduler.runtime_settings().retry_settings(),
        videnoa_controller::domain::RetrySettingsDto {
            initial_seconds: 2,
            maximum_seconds: 30,
            max_attempts: 4,
        }
    );
    let document = fs::read_to_string(&fixture.config_file)?;
    assert!(document.contains("health_seconds = 11"));
    assert!(document.contains("poll_seconds = 7"));
    assert!(document.contains("max_attempts = 4"));
    Ok(initial + 1)
}

async fn pause_and_reject_stale_resume(fixture: &Fixture, version: u64) -> TestResult {
    let paused = fixture
        .router
        .clone()
        .oneshot(Fixture::request(
            "POST",
            "/api/scheduler/pause",
            Some(&json!({"version": version})),
        )?)
        .await?;
    assert_eq!(paused.status(), StatusCode::OK);
    assert_eq!(json_body(paused).await?["scheduler"]["paused"], true);
    let stale = fixture
        .router
        .clone()
        .oneshot(Fixture::request(
            "POST",
            "/api/scheduler/resume",
            Some(&json!({"version": version})),
        )?)
        .await?;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    Ok(())
}

#[tokio::test]
async fn invalid_settings_and_cancelled_retry_return_typed_conflicts() -> TestResult {
    let fixture = Fixture::new().await?;
    let response = fixture
        .router
        .clone()
        .oneshot(Fixture::request("GET", "/api/settings", None)?)
        .await?;
    let settings = json_body(response).await?;
    let invalid = fixture
        .router
        .clone()
        .oneshot(Fixture::request(
            "PUT",
            "/api/settings",
            Some(&settings_update(
                &settings,
                0,
                settings["timeouts"]["transfer_seconds"]
                    .as_u64()
                    .ok_or("transfer timeout missing")?,
            )),
        )?)
        .await?;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(invalid).await?["error"]["field_errors"][0]["field"],
        "health_seconds"
    );
    let excessive = fixture
        .router
        .clone()
        .oneshot(Fixture::request(
            "PUT",
            "/api/settings",
            Some(&settings_update(
                &settings,
                settings["timeouts"]["health_seconds"]
                    .as_u64()
                    .ok_or("health timeout missing")?,
                3_153_600_001,
            )),
        )?)
        .await?;
    assert_eq!(excessive.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        json_body(excessive).await?["error"]["field_errors"][0]["field"],
        "transfer_seconds"
    );

    let task_id = create_api_task(&fixture, "task-14-retry").await?;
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
    let retry = fixture
        .router
        .clone()
        .oneshot(Fixture::request(
            "POST",
            &format!("/api/tasks/{task_id}/retry"),
            Some(&json!({"version": 1})),
        )?)
        .await?;
    assert_eq!(retry.status(), StatusCode::CONFLICT);
    assert_eq!(json_body(retry).await?["error"]["code"], "conflict");
    Ok(())
}

fn settings_update(settings: &Value, health_seconds: u64, transfer_seconds: u64) -> Value {
    json!({
        "version": settings["version"],
        "paths": settings["paths"],
        "server": settings["server"],
        "auth": {
            "secure_cookie": settings["secure_cookie"],
            "session_absolute_seconds": settings["session_absolute_seconds"],
            "session_idle_seconds": settings["session_idle_seconds"]
        },
        "scheduler": settings["scheduler"],
        "timeouts": {
            "health_seconds": health_seconds,
            "poll_seconds": 7,
            "transfer_seconds": transfer_seconds
        },
        "retry": {
            "initial_seconds": 2,
            "maximum_seconds": 30,
            "max_attempts": 4
        }
    })
}

#[tokio::test]
async fn session_settings_have_no_fixed_day_limit() -> TestResult {
    let fixture = Fixture::new().await?;
    let response = fixture
        .router
        .clone()
        .oneshot(Fixture::request("GET", "/api/settings", None)?)
        .await?;
    let settings = json_body(response).await?;
    let mut update = settings_update(&settings, 11, 301);
    update["auth"]["session_absolute_seconds"] = json!(31_536_000);
    update["auth"]["session_idle_seconds"] = json!(2_592_000);
    let response = fixture
        .router
        .clone()
        .oneshot(Fixture::request("PUT", "/api/settings", Some(&update))?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let saved = json_body(response).await?;
    assert_eq!(saved["session_absolute_seconds"], 31_536_000);
    assert_eq!(saved["session_idle_seconds"], 2_592_000);
    let document = fs::read_to_string(&fixture.config_file)?;
    assert!(document.contains("session_absolute_seconds = 31536000"));
    assert!(document.contains("session_idle_seconds = 2592000"));
    Ok(())
}

#[tokio::test]
async fn settings_updates_keep_iroh_relays_from_the_config_file() -> TestResult {
    // Given: a Controller whose controller.toml lists a self-hosted relay.
    let fixture = Fixture::with_iroh_relays(&["https://relay.example.test"]).await?;
    let response = fixture
        .router
        .clone()
        .oneshot(Fixture::request("GET", "/api/settings", None)?)
        .await?;
    let settings = json_body(response).await?;

    // When: runtime settings are saved through the API, which rewrites the file.
    let response = fixture
        .router
        .clone()
        .oneshot(Fixture::request(
            "PUT",
            "/api/settings",
            Some(&settings_update(&settings, 12, 302)),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);

    // Then: the relay section the API does not manage is kept.
    let document = fs::read_to_string(&fixture.config_file)?;
    assert!(document.contains("health_seconds = 12"), "{document}");
    let reloaded =
        videnoa_controller::config::ControllerConfig::from_toml_in(&document, &fixture.workspace)?;
    assert_eq!(reloaded.iroh.relay_urls, ["https://relay.example.test"]);
    Ok(())
}

#[tokio::test]
async fn settings_updates_keep_history_retention_from_the_config_file() -> TestResult {
    // Given: a Controller whose controller.toml keeps 30 days of task history.
    let days = std::num::NonZeroU32::new(30).ok_or("30 is not zero")?;
    let fixture = Fixture::with_history_retention(days).await?;
    let response = fixture
        .router
        .clone()
        .oneshot(Fixture::request("GET", "/api/settings", None)?)
        .await?;
    let settings = json_body(response).await?;

    // When: runtime settings are saved through the API, which rewrites the file.
    let response = fixture
        .router
        .clone()
        .oneshot(Fixture::request(
            "PUT",
            "/api/settings",
            Some(&settings_update(&settings, 12, 302)),
        )?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);

    // Then: the retention the API does not manage is kept.
    let document = fs::read_to_string(&fixture.config_file)?;
    assert!(document.contains("health_seconds = 12"), "{document}");
    let reloaded =
        videnoa_controller::config::ControllerConfig::from_toml_in(&document, &fixture.workspace)?;
    assert_eq!(reloaded.history.retention_days, Some(days));
    Ok(())
}

#[tokio::test]
async fn iroh_relays_are_edited_through_settings_and_apply_after_restart() -> TestResult {
    // Given: a Controller started on the public N0 network.
    let fixture = Fixture::new().await?;
    let router = &fixture.router;
    let get = || {
        let router = router.clone();
        async move {
            let response = router
                .oneshot(Fixture::request("GET", "/api/settings", None)?)
                .await?;
            json_body(response).await
        }
    };
    let put = |body: Value| {
        let router = router.clone();
        async move {
            let response = router
                .oneshot(Fixture::request("PUT", "/api/settings", Some(&body))?)
                .await?;
            let status = response.status();
            TestResult::Ok((status, json_body(response).await?))
        }
    };
    let settings = get().await?;
    assert_eq!(
        settings["iroh"],
        json!({"relay_urls": [], "use_public_relays": false, "restart_required": false})
    );

    // When: relays are saved.
    let mut update = settings_update(&settings, 10, 300);
    update["iroh"] = json!({
        "relay_urls": ["https://relay.example.test"],
        "use_public_relays": true
    });
    let (status, saved) = put(update).await?;

    // Then: they are durable and reported as pending until the next start.
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(
        saved["iroh"],
        json!({
            "relay_urls": ["https://relay.example.test"],
            "use_public_relays": true,
            "restart_required": true
        })
    );
    // The scheduler stays controllable: only the path restart locks it.
    assert_eq!(saved["restart_required"], false);
    let document = fs::read_to_string(&fixture.config_file)?;
    let reloaded =
        videnoa_controller::config::ControllerConfig::from_toml_in(&document, &fixture.workspace)?;
    assert_eq!(reloaded.iroh.relay_urls, ["https://relay.example.test"]);
    assert!(reloaded.iroh.use_public_relays);

    // An invalid URL is a field error and changes nothing.
    let mut invalid = settings_update(&saved, 10, 300);
    invalid["iroh"] = json!({"relay_urls": ["ftp://relay.example.test"]});
    let (status, body) = put(invalid).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["field_errors"][0]["field"], "iroh");
    assert_eq!(
        get().await?["iroh"]["relay_urls"],
        json!(["https://relay.example.test"])
    );

    // Clearing them matches the running configuration again.
    let mut cleared = settings_update(&saved, 10, 300);
    cleared["iroh"] = json!({"relay_urls": []});
    let (status, body) = put(cleared).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["iroh"]["restart_required"], false);
    Ok(())
}

/// Runs a task on `worker_id` until its download fails with `failure`, and
/// leaves part of the download in the active cache root, as a real download
/// would. Returns the task and its folder in the cache root.
async fn download_failure_with_cached_output(
    fixture: &Fixture,
    worker_id: WorkerId,
    remote_job_id: RemoteJobId,
    idempotency_key: &str,
    failure: LifecycleFailure,
) -> TestResult<(TaskId, PathBuf)> {
    let (task_id, attempt_id) =
        create_submitted_task(fixture, worker_id, remote_job_id, idempotency_key).await?;
    let service = LifecycleService::new(fixture.store.clone());
    for command in [
        AdvanceCommand::FinishProcessing,
        AdvanceCommand::StartDownload,
    ] {
        advance(&fixture.store, &service, task_id, attempt_id, command).await?;
    }
    fail_task(&fixture.store, task_id, attempt_id, failure).await?;
    let cached = fixture.workspace.join("data").join(task_id.to_string());
    fs::create_dir(&cached)?;
    fs::write(cached.join("output.part"), b"partial download")?;
    Ok((task_id, cached))
}

fn retryable_download_failure() -> LifecycleFailure {
    LifecycleFailure::downstream(DownstreamFailure::Download, "connection reset")
}

async fn current_settings(fixture: &Fixture) -> TestResult<Value> {
    let response = fixture
        .router
        .clone()
        .oneshot(Fixture::request("GET", "/api/settings", None)?)
        .await?;
    json_body(response).await
}

async fn put_settings(fixture: &Fixture, body: &Value) -> TestResult<(StatusCode, Value)> {
    let response = fixture
        .router
        .clone()
        .oneshot(Fixture::request("PUT", "/api/settings", Some(body))?)
        .await?;
    let status = response.status();
    Ok((status, json_body(response).await?))
}

/// A paused-scheduler update that moves the roots to `data_root` and `cache_root`.
fn path_update(settings: &Value, data_root: &Value, cache_root: &Value) -> Value {
    let mut update = settings_update(settings, 10, 300);
    update["paths"] = json!({"data_root": data_root, "cache_root": cache_root});
    update["scheduler"]["paused"] = json!(true);
    update
}

#[tokio::test]
async fn cache_root_change_waits_for_failed_tasks_that_can_resume_from_cached_files() -> TestResult
{
    // Given: a download failure a retry would resume from files in the cache root.
    let fixture = Fixture::new().await?;
    let remote_job_id = RemoteJobId::random();
    let remote = retry_remote(Ok(retry_job(remote_job_id))).await?;
    let worker_id = create_online_retry_worker(&fixture, remote.address).await?;
    let (task_id, cached) = download_failure_with_cached_output(
        &fixture,
        worker_id,
        remote_job_id,
        "cache-root-download-failure",
        retryable_download_failure(),
    )
    .await?;
    let settings = current_settings(&fixture).await?;
    let moved_cache = json!(fixture.workspace.join("moved-cache"));
    let update = path_update(&settings, &settings["paths"]["data_root"], &moved_cache);
    let document = fs::read_to_string(&fixture.config_file)?;

    // When: the operator moves the cache root.
    let (status, body) = put_settings(&fixture, &update).await?;

    // Then: the move is refused and nothing is saved.
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let field_error = &body["error"]["field_errors"][0];
    assert_eq!(field_error["field"], "paths.cache_root");
    assert!(
        field_error["message"]
            .as_str()
            .is_some_and(|message| message.contains("cache_root")),
        "{body}"
    );
    assert_eq!(current_settings(&fixture).await?, settings);
    assert_eq!(fs::read_to_string(&fixture.config_file)?, document);
    assert!(cached.join("output.part").is_file());

    // When: the failed task is discarded, which deletes its cached files.
    let version = fixture
        .store
        .task(task_id)
        .await?
        .ok_or("task missing")?
        .version;
    let discarded = fixture
        .router
        .clone()
        .oneshot(Fixture::request(
            "POST",
            &format!("/api/tasks/{task_id}/discard"),
            Some(&json!({"version": version})),
        )?)
        .await?;
    assert_eq!(discarded.status(), StatusCode::OK);
    assert!(!cached.exists());

    // Then: the same move is saved for the next start.
    let (status, body) = put_settings(&fixture, &update).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["paths"]["cache_root"], moved_cache);
    assert_eq!(body["restart_required"], true);
    remote.server.abort();
    Ok(())
}

#[tokio::test]
async fn failed_task_with_cached_files_leaves_other_settings_editable() -> TestResult {
    // Given: a download failure a retry would resume from files in the cache root.
    let fixture = Fixture::new().await?;
    let remote_job_id = RemoteJobId::random();
    let remote = retry_remote(Ok(retry_job(remote_job_id))).await?;
    let worker_id = create_online_retry_worker(&fixture, remote.address).await?;
    let (_, cached) = download_failure_with_cached_output(
        &fixture,
        worker_id,
        remote_job_id,
        "cache-root-unrelated-settings",
        retryable_download_failure(),
    )
    .await?;

    // When: only timeouts and retry settings change.
    let settings = current_settings(&fixture).await?;
    let (status, body) = put_settings(&fixture, &settings_update(&settings, 12, 301)).await?;

    // Then: they are saved.
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["timeouts"]["health_seconds"], 12);

    // When: data_root moves and cache_root stays where the files are.
    let moved_data = json!(fixture.workspace.join("moved-data"));
    let update = path_update(&body, &moved_data, &body["paths"]["cache_root"]);
    let (status, body) = put_settings(&fixture, &update).await?;

    // Then: the move is saved and the cached files stay where a retry reads them.
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["paths"]["data_root"], moved_data);
    assert_eq!(
        body["paths"]["cache_root"],
        json!(fixture.workspace.join("data"))
    );
    assert!(cached.join("output.part").is_file());
    remote.server.abort();
    Ok(())
}

#[tokio::test]
async fn cache_root_change_ignores_failed_tasks_no_retry_can_resume() -> TestResult {
    // Given: a download failure that no retry may resume, with files left behind.
    let fixture = Fixture::new().await?;
    let worker_id = create_online_retry_worker(&fixture, "127.0.0.1:9".parse()?).await?;
    let (task_id, _) = download_failure_with_cached_output(
        &fixture,
        worker_id,
        RemoteJobId::random(),
        "cache-root-terminal-failure",
        LifecycleFailure::terminal(
            TaskStatus::Downloading,
            FailureStage::Download,
            FailureCode::TransferFailed,
            "output was rejected",
        ),
    )
    .await?;
    let settings = current_settings(&fixture).await?;
    let moved_cache = json!(fixture.workspace.join("moved-cache"));

    // When: the operator moves the cache root.
    let (status, body) = put_settings(
        &fixture,
        &path_update(&settings, &settings["paths"]["data_root"], &moved_cache),
    )
    .await?;

    // Then: the move is saved, and the task still cannot be retried, so
    // nothing reads its files before the restart either.
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["paths"]["cache_root"], moved_cache);
    let task = fixture.store.task(task_id).await?.ok_or("task missing")?;
    let retry = fixture
        .router
        .clone()
        .oneshot(Fixture::request(
            "POST",
            &format!("/api/tasks/{task_id}/retry"),
            Some(&json!({"version": task.version})),
        )?)
        .await?;
    assert!(retry.status().is_client_error(), "{}", retry.status());
    let task = fixture.store.task(task_id).await?.ok_or("task missing")?;
    assert_eq!(task.status, TaskStatus::Failed);
    Ok(())
}

#[tokio::test]
async fn cache_root_change_ignores_failed_tasks_whose_worker_was_deleted() -> TestResult {
    // Given: a retryable download failure whose Worker was then deleted.
    let fixture = Fixture::new().await?;
    let worker_id = create_online_retry_worker(&fixture, "127.0.0.1:9".parse()?).await?;
    download_failure_with_cached_output(
        &fixture,
        worker_id,
        RemoteJobId::random(),
        "cache-root-deleted-worker",
        retryable_download_failure(),
    )
    .await?;
    let deleted = fixture
        .router
        .clone()
        .oneshot(Fixture::request(
            "DELETE",
            &format!("/api/workers/{worker_id}?version=1"),
            None,
        )?)
        .await?;
    assert_eq!(deleted.status(), StatusCode::OK);
    let settings = current_settings(&fixture).await?;
    let moved_cache = json!(fixture.workspace.join("moved-cache"));

    // When: the operator moves the cache root.
    let (status, body) = put_settings(
        &fixture,
        &path_update(&settings, &settings["paths"]["data_root"], &moved_cache),
    )
    .await?;

    // Then: the move is saved, since no retry can reach that Worker.
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["paths"]["cache_root"], moved_cache);
    Ok(())
}

#[tokio::test]
async fn path_change_still_waits_for_active_tasks() -> TestResult {
    // Given: a queued task.
    let fixture = Fixture::new().await?;
    create_api_task(&fixture, "path-change-active-task").await?;
    let settings = current_settings(&fixture).await?;
    let moved_cache = json!(fixture.workspace.join("moved-cache"));

    // When: the operator moves the cache root.
    let (status, body) = put_settings(
        &fixture,
        &path_update(&settings, &settings["paths"]["data_root"], &moved_cache),
    )
    .await?;

    // Then: the move waits for the task.
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let field_error = &body["error"]["field_errors"][0];
    assert_eq!(field_error["field"], "paths");
    assert!(
        field_error["message"]
            .as_str()
            .is_some_and(|message| message.contains("active tasks")),
        "{body}"
    );
    Ok(())
}
