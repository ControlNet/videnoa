use anyhow::Result;
use axum::http::StatusCode;

use super::{persisted_job_count, request, response_json, JobStatus, RunFixture};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replay_after_restart_returns_same_cancelled_job_without_replacement() -> Result<()> {
    // Given: a keyed job durably queued while the old executor is blocked.
    let fixture = RunFixture::new(500)?;
    let permit = fixture
        .state
        .inner
        .gpu_semaphore
        .clone()
        .acquire_owned()
        .await?;
    let params = serde_json::json!({"input": "restart.mkv"});
    let (created_status, created) = response_json(
        fixture.router(),
        request(Some("restart-key"), params.clone()),
    )
    .await?;
    assert_eq!(created_status, StatusCode::CREATED);
    let job_id = created["id"].as_str().expect("job id").to_string();
    fixture
        .state
        .inner
        .jobs
        .get(&job_id)
        .expect("queued job")
        .cancel_token
        .cancel();
    tokio::task::yield_now().await;

    // When: a new AppState starts from the same database and receives the replay.
    let fixture = fixture.restarted().await?;
    let restarted = &fixture.state;
    let restored = restarted.inner.jobs.get(&job_id).expect("restored job");
    assert_eq!(restored.status, JobStatus::Cancelled);
    drop(restored);
    let (replay_status, replay) = response_json(
        super::app_router(restarted.clone()),
        request(Some("restart-key"), params),
    )
    .await?;

    // Then: the original UUID and restart-cancelled status remain visible.
    assert_eq!(replay_status, StatusCode::OK);
    assert_eq!(replay["id"], job_id);
    assert_eq!(replay["status"], "cancelled");
    assert_eq!(persisted_job_count(&fixture.data_dir)?, 1);
    assert_eq!(restarted.inner.jobs.len(), 1);
    drop(permit);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replay_of_a_job_that_did_not_load_is_not_reported_as_shutdown() -> Result<()> {
    // Given: a keyed job whose stored workflow became undecodable, so the
    // restarted worker skips it while its row and key stay in the database.
    let fixture = RunFixture::new(0)?;
    let params = serde_json::json!({"input": "undecodable.mkv"});
    let (created_status, created) = response_json(
        fixture.router(),
        request(Some("undecodable-key"), params.clone()),
    )
    .await?;
    assert_eq!(created_status, StatusCode::CREATED);
    let job_id = created["id"].as_str().expect("job id").to_string();
    rusqlite::Connection::open(fixture.data_dir.join("jobs.db"))?.execute(
        "UPDATE jobs SET workflow_json = 'not json' WHERE id = ?1",
        [&job_id],
    )?;
    let fixture = fixture.restarted().await?;
    assert!(fixture.state.inner.jobs.get(&job_id).is_none());

    // When: the same request is replayed.
    let (status, body) =
        response_json(fixture.router(), request(Some("undecodable-key"), params)).await?;

    // Then: the error names the job store, not a shutdown to wait out.
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["code"], "job_store_unavailable", "{body}");
    Ok(())
}
