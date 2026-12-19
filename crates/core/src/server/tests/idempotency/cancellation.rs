use anyhow::Result;
use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::Value;
use tower::ServiceExt;

use super::{persisted_job_count, request, response_json, RunFixture};

fn cancel(key: &str) -> Request<Body> {
    Request::builder()
        .method("DELETE")
        .uri(format!("/api/jobs/by-idempotency-key/{key}"))
        .body(Body::empty())
        .expect("build request")
}

/// The status and, when there is one, the JSON body.
async fn send(router: Router, request: Request<Body>) -> Result<(StatusCode, Option<Value>)> {
    let response = router.oneshot(request).await?;
    let status = response.status();
    let body = to_bytes(response.into_body(), 1024 * 1024).await?;
    let json = if body.is_empty() {
        None
    } else {
        Some(serde_json::from_slice(&body)?)
    };
    Ok((status, json))
}

fn cancelled_key_count(data_dir: &std::path::Path) -> Result<i64> {
    let connection = rusqlite::Connection::open(data_dir.join("jobs.db"))?;
    Ok(connection.query_row(
        "SELECT COUNT(*) FROM cancelled_idempotency_keys",
        [],
        |row| row.get(0),
    )?)
}

/// Holds every idempotent claim right after its SQLite insert until the
/// returned sender is used, and reports the claimed job id.
fn hold_claims(
    fixture: &RunFixture,
) -> (
    tokio::sync::oneshot::Receiver<String>,
    std::sync::mpsc::Sender<()>,
) {
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<String>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let entered_tx = std::sync::Mutex::new(Some(entered_tx));
    let release_rx = std::sync::Mutex::new(release_rx);
    *fixture
        .state
        .inner
        .after_job_claim_hook
        .lock()
        .expect("claim hook lock") = Some(std::sync::Arc::new(move |job_id: &str| {
        if let Some(tx) = entered_tx.lock().expect("entered lock").take() {
            let _ = tx.send(job_id.to_owned());
        }
        let _ = release_rx.lock().expect("release lock").recv();
    }));
    (entered_rx, release_tx)
}

fn delete_job(id: &str) -> Request<Body> {
    Request::builder()
        .method("DELETE")
        .uri(format!("/api/jobs/{id}"))
        .body(Body::empty())
        .expect("build request")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleting_a_keyed_jobs_history_refuses_a_late_duplicate_run() -> Result<()> {
    // Given: a keyed run that was accepted and then cancelled.
    let fixture = RunFixture::new(200)?;
    let key = "deleted-history-key";
    let params = serde_json::json!({"input": "deleted.mkv"});
    let (status, created) =
        response_json(fixture.router(), request(Some(key), params.clone())).await?;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let job_id = created["id"].as_str().expect("job id").to_owned();
    let (status, _) = send(fixture.router(), delete_job(&job_id)).await?;
    assert_eq!(status, StatusCode::NO_CONTENT);
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while !fixture
            .state
            .inner
            .jobs
            .get(&job_id)
            .is_some_and(|job| job.status.is_terminal())
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the cancelled job finishes");
    assert_eq!(cancelled_key_count(&fixture.data_dir)?, 0);

    // When: its history is deleted.
    let (status, _) = send(fixture.router(), delete_job(&job_id)).await?;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(persisted_job_count(&fixture.data_dir)?, 0);

    // Then: a delayed duplicate of the original run creates no new job.
    let (status, body) = response_json(fixture.router(), request(Some(key), params)).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "submission_cancelled", "{body}");
    assert_eq!(persisted_job_count(&fixture.data_dir)?, 0);
    assert!(fixture.state.inner.jobs.is_empty());
    assert_eq!(cancelled_key_count(&fixture.data_dir)?, 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_key_refuses_a_late_run_even_after_a_restart() -> Result<()> {
    // Given: a worker that never saw a run with the key.
    let fixture = RunFixture::new(0)?;
    let params = serde_json::json!({"input": "late.mkv"});

    // When: a client cancels the key.
    let (status, body) = send(fixture.router(), cancel("late-key")).await?;

    // Then: the key is fenced without a job.
    assert_eq!(status, StatusCode::NO_CONTENT, "{body:?}");
    assert!(body.is_none());
    assert_eq!(cancelled_key_count(&fixture.data_dir)?, 1);

    // When: the run a crashed client left in flight arrives.
    let (status, body) =
        response_json(fixture.router(), request(Some("late-key"), params.clone())).await?;

    // Then: it is refused and creates no job.
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "submission_cancelled", "{body}");
    assert_eq!(persisted_job_count(&fixture.data_dir)?, 0);
    assert!(fixture.state.inner.jobs.is_empty());

    // And: cancelling again is harmless, and the fence survives a restart.
    let (status, _) = send(fixture.router(), cancel("late-key")).await?;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let fixture = fixture.restarted().await?;
    let (status, body) = response_json(fixture.router(), request(Some("late-key"), params)).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "submission_cancelled", "{body}");
    assert_eq!(persisted_job_count(&fixture.data_dir)?, 0);
    assert_eq!(cancelled_key_count(&fixture.data_dir)?, 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_an_accepted_key_answers_its_job_and_fences_nothing() -> Result<()> {
    // Given: a run accepted under the key.
    let fixture = RunFixture::new(0)?;
    let params = serde_json::json!({"input": "accepted.mkv"});
    let (created_status, created) = response_json(
        fixture.router(),
        request(Some("accepted-key"), params.clone()),
    )
    .await?;
    assert_eq!(created_status, StatusCode::CREATED, "{created}");

    // When: a client cancels the key.
    let (status, body) = send(fixture.router(), cancel("accepted-key")).await?;

    // Then: it learns the job, as from the GET, and the key is not fenced.
    assert_eq!(status, StatusCode::OK);
    let body = body.expect("receipt body");
    assert_eq!(body["id"], created["id"]);
    assert_eq!(body["created_at"], created["created_at"]);
    assert_eq!(cancelled_key_count(&fixture.data_dir)?, 0);
    let job_id = created["id"].as_str().expect("job id");
    let job = fixture.state.inner.jobs.get(job_id).expect("job is kept");
    assert!(job.cancel_request.is_none());
    drop(job);

    // And: a replay still finds the same job.
    let (status, replay) =
        response_json(fixture.router(), request(Some("accepted-key"), params)).await?;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["id"], created["id"]);
    assert_eq!(persisted_job_count(&fixture.data_dir)?, 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_waits_for_an_in_flight_run_and_answers_the_job_it_accepted() -> Result<()> {
    // Given: a run with the key held between its SQLite claim and acceptance.
    let fixture = RunFixture::new(0)?;
    let (entered, release) = hold_claims(&fixture);
    let key = "cancel-in-flight-accepted";
    let submit_router = fixture.router();
    let submit = tokio::spawn(async move {
        response_json(
            submit_router,
            request(Some(key), serde_json::json!({"input": "a.mkv"})),
        )
        .await
    });
    let claimed_id = tokio::time::timeout(std::time::Duration::from_secs(5), entered)
        .await
        .expect("POST /api/run reached the claim hook")?;

    // When: a client cancels the key meanwhile.
    let cancel_router = fixture.router();
    let mut cancelling = tokio::spawn(async move { send(cancel_router, cancel(key)).await });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        !cancelling.is_finished(),
        "cancel must wait for the in-flight run to be accepted or rolled back"
    );
    release.send(()).expect("release claim hook");

    // Then: the run is accepted and the cancel answers its job.
    let (submit_status, submit_body) = submit.await??;
    assert_eq!(submit_status, StatusCode::CREATED, "{submit_body}");
    let (status, body) = tokio::time::timeout(std::time::Duration::from_secs(5), &mut cancelling)
        .await
        .expect("cancel finished after the run was accepted")??;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.expect("receipt body")["id"], claimed_id);
    assert_eq!(cancelled_key_count(&fixture.data_dir)?, 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_after_an_in_flight_run_rolls_back_fences_the_key() -> Result<()> {
    // Given: a run with the key held between its SQLite claim and acceptance,
    // and a cancel already waiting behind it.
    let fixture = RunFixture::new(0)?;
    let (entered, release) = hold_claims(&fixture);
    let key = "cancel-in-flight-rolled-back";
    let params = serde_json::json!({"input": "a.mkv"});
    let submit_router = fixture.router();
    let submit_params = params.clone();
    let submit = tokio::spawn(async move {
        response_json(submit_router, request(Some(key), submit_params)).await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), entered)
        .await
        .expect("POST /api/run reached the claim hook")?;
    let cancel_router = fixture.router();
    let cancelling = tokio::spawn(async move { send(cancel_router, cancel(key)).await });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(!cancelling.is_finished());

    // When: the worker starts shutting down, so the run rolls back.
    fixture.state.begin_shutdown();
    release.send(()).expect("release claim hook");

    // Then: the run fails, and the cancel fences the key it never accepted.
    let (submit_status, submit_body) = submit.await??;
    assert_eq!(
        submit_status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{submit_body}"
    );
    let (status, body) = cancelling.await??;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body:?}");
    assert_eq!(persisted_job_count(&fixture.data_dir)?, 0);
    assert_eq!(cancelled_key_count(&fixture.data_dir)?, 1);

    // And: a replay after the restart is refused.
    let fixture = fixture.restarted().await?;
    let (status, body) = response_json(fixture.router(), request(Some(key), params)).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "submission_cancelled", "{body}");
    assert_eq!(persisted_job_count(&fixture.data_dir)?, 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_refuses_a_bad_key_and_a_shutting_down_worker() -> Result<()> {
    let fixture = RunFixture::new(0)?;
    let (status, body) = send(fixture.router(), cancel("bad%20key")).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body.expect("error body")["code"], "invalid_idempotency_key");

    fixture.state.begin_shutdown();
    let (status, body) = send(fixture.router(), cancel("shutdown-key")).await?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body.expect("error body")["code"], "shutting_down");
    assert_eq!(cancelled_key_count(&fixture.data_dir)?, 0);
    Ok(())
}

/// Workers v0.1.11 and v0.1.12 route only `GET` here. Their router answers
/// another method on the path with 405, not with the SPA fallback or 404,
/// which is how a Controller tells them apart.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unrouted_method_on_the_key_path_answers_405() -> Result<()> {
    let fixture = RunFixture::new(0)?;
    let (status, _) = send(
        fixture.router(),
        Request::builder()
            .method("PUT")
            .uri("/api/jobs/by-idempotency-key/any-key")
            .body(Body::empty())?,
    )
    .await?;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    Ok(())
}
