use std::future::Future;
use std::time::Duration;

use videnoa_controller::domain::{TaskStatus, WorkerId, WorkflowName};

use crate::mock_videnoa::faults::{Fault, ResponseFault};
use crate::mock_videnoa::journal::Route;
use crate::mock_videnoa::server::MockVidenoa;
use crate::support::{ControllerFixture, TestResult};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api_registered_worker_refresh_wakes_queued_scheduling() -> TestResult {
    // Given: a queued API task and a healthy worker registered only through Controller HTTP.
    let worker = MockVidenoa::start_persistent().await?;
    let fixture = ControllerFixture::start().await?;
    let task = fixture.create_task("health-wake", b"input-video").await?;
    let registered = fixture.register_worker(&worker, "health-wake").await?;

    // When: the production health runtime discovers the worker.
    let durable = wait_for_worker(&fixture, registered.id, |record| record.online).await?;
    let assigned = wait_for_task(&fixture, &task, |status| status != TaskStatus::Queued).await?;

    // Then: compatible capability evidence is durable and scheduling creates an attempt.
    assert!(durable
        .capabilities
        .workflows
        .iter()
        .any(|workflow| { workflow.name == WorkflowName::new("eligible-workflow.json") }));
    assert_eq!(assigned.attempts.len(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_probe_persists_backoff_and_recovers_without_losing_capabilities() -> TestResult {
    // Given: an online compatible worker whose next health response fails once.
    let worker = MockVidenoa::start().await?;
    let fixture = ControllerFixture::start().await?;
    let registered = fixture.register_worker(&worker, "health-retry").await?;
    let initial = wait_for_worker(&fixture, registered.id, |record| record.online).await?;
    worker
        .set_fault(Fault::Response(ResponseFault {
            route: Route::Health,
            status: 503,
            body: Vec::new(),
        }))
        .await;

    // When: the periodic probe observes the transient outage.
    let failed = wait_for_worker(&fixture, registered.id, |record| {
        !record.online && record.health_retry_count == 1
    })
    .await?;

    // Then: retry state is bounded, useful durable evidence remains, and recovery clears failure.
    assert_eq!(failed.capabilities, initial.capabilities);
    assert!(failed.next_health_check_at.is_some());
    assert_eq!(
        failed.last_error.as_deref(),
        Some("worker health check failed")
    );
    let recovered = wait_for_worker(&fixture, registered.id, |record| {
        record.online && record.health_retry_count == 0 && record.last_error.is_none()
    })
    .await?;
    assert_eq!(
        recovered.capabilities.workflows,
        initial.capabilities.workflows
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn probe_records_workflows_the_worker_would_reject() -> TestResult {
    // Given: a worker whose saved workflow fails its own run validation.
    let worker = MockVidenoa::start().await?;
    worker
        .set_fault(Fault::InvalidWorkflow {
            name: "eligible-workflow".to_owned(),
            error: "workflow validation failed: unknown node type 'Blur'".to_owned(),
        })
        .await;
    let fixture = ControllerFixture::start().await?;

    // When: the production health runtime probes it.
    let registered = fixture.register_worker(&worker, "health-invalid").await?;
    let durable = wait_for_worker(&fixture, registered.id, |record| record.online).await?;

    // Then: the workflow is durable as invalid with its reason and is not schedulable.
    let workflow = WorkflowName::new("eligible-workflow.json");
    assert!(durable
        .capabilities
        .workflows
        .iter()
        .all(|summary| summary.name != workflow));
    assert_eq!(
        durable
            .capabilities
            .invalid_workflows
            .iter()
            .map(|invalid| (invalid.name.clone(), invalid.reason.as_str()))
            .collect::<Vec<_>>(),
        vec![(
            workflow,
            "workflow validation failed: unknown node type 'Blur'"
        )]
    );
    assert_ne!(durable.capabilities.workflows, []);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn workflow_interface_400_keeps_worker_online_and_marks_workflow_invalid() -> TestResult {
    // Given: a healthy worker whose first workflow interface route answers HTTP 400.
    let worker = MockVidenoa::start().await?;
    worker
        .set_fault(Fault::Response(ResponseFault {
            route: Route::Interface,
            status: 400,
            body: br#"{"error":"invalid JSON"}"#.to_vec(),
        }))
        .await;
    let fixture = ControllerFixture::start().await?;

    // When: the production health runtime probes it.
    let registered = fixture
        .register_worker_without_wait(&worker, "health-interface-400", true)
        .await?;
    let durable = wait_for_worker(&fixture, registered.id, |record| {
        record.version > registered.version
    })
    .await?;

    // Then: the first probe brings the worker online and records only that workflow invalid.
    assert!(durable.online);
    assert_eq!(durable.last_error, None);
    assert_ne!(durable.capabilities.workflows, []);
    assert_eq!(durable.capabilities.invalid_workflows.len(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn disabled_worker_is_not_probed_or_scheduled() -> TestResult {
    // Given: a healthy remote registered disabled and a compatible queued task.
    let worker = MockVidenoa::start().await?;
    let fixture = ControllerFixture::start().await?;
    let registered = fixture
        .register_worker_enabled(&worker, "health-disabled", false)
        .await?;
    let task = fixture
        .create_task("health-disabled", b"input-video")
        .await?;

    // When: more than one refresh cadence elapses.
    tokio::time::sleep(Duration::from_millis(1_200)).await;

    // Then: disabled policy prevents both remote observation and reservation.
    let durable = fixture
        .store
        .worker(registered.id)
        .await?
        .ok_or_else(|| std::io::Error::other("worker missing"))?;
    assert!(!durable.online);
    assert_eq!(worker.counters().await.get(Route::Health), 0);
    assert_eq!(fixture.task(&task).await?.task.status, TaskStatus::Queued);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn expired_capability_cache_replaces_durable_catalog() -> TestResult {
    // Given: an online worker with the normal compatible catalog.
    let worker = MockVidenoa::start().await?;
    let fixture = ControllerFixture::start().await?;
    let registered = fixture
        .register_worker(&worker, "health-capability")
        .await?;
    wait_for_worker(&fixture, registered.id, |record| record.online).await?;
    worker
        .set_fault(Fault::Response(ResponseFault {
            route: Route::Workflows,
            status: 200,
            body: b"[]".to_vec(),
        }))
        .await;
    worker
        .set_fault(Fault::Response(ResponseFault {
            route: Route::Presets,
            status: 200,
            body: b"[]".to_vec(),
        }))
        .await;

    // When: the cache reaches its cadence boundary and discovery returns a changed catalog.
    let changed = wait_for_worker(&fixture, registered.id, |record| {
        record.online && record.capabilities.workflows.is_empty()
    })
    .await?;

    // Then: the changed catalog replaces durable compatibility instead of stale cache evidence.
    assert!(changed.capabilities.refreshed_at.is_some());
    assert!(worker.counters().await.get(Route::Workflows) >= 2);
    assert!(worker.counters().await.get(Route::Presets) >= 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn offline_worker_does_not_block_healthy_peer_or_shutdown() -> TestResult {
    // Given: one worker returns failures while a second worker is healthy.
    let offline = MockVidenoa::start().await?;
    offline
        .set_fault(Fault::Response(ResponseFault {
            route: Route::Health,
            status: 503,
            body: Vec::new(),
        }))
        .await;
    let healthy = MockVidenoa::start().await?;
    let fixture = ControllerFixture::start().await?;
    let failed = fixture
        .register_worker_without_wait(&offline, "health-offline", true)
        .await?;
    let ready = fixture.register_worker(&healthy, "health-healthy").await?;

    // When: both independent probes execute and the runtime is stopped normally.
    wait_for_worker(&fixture, failed.id, |record| record.health_retry_count == 1).await?;
    wait_for_worker(&fixture, ready.id, |record| record.online).await?;
    fixture.stop().await?;

    // Then: graceful shutdown joined the health service without leaking its admitted stages.
    Ok(())
}

async fn wait_for_worker(
    fixture: &ControllerFixture,
    id: WorkerId,
    predicate: impl Fn(&videnoa_controller::persistence::WorkerRecord) -> bool,
) -> TestResult<videnoa_controller::persistence::WorkerRecord> {
    wait_for(|| async {
        fixture
            .store
            .worker(id)
            .await
            .ok()
            .flatten()
            .filter(&predicate)
    })
    .await
}

async fn wait_for_task(
    fixture: &ControllerFixture,
    task: &videnoa_controller::domain::Task,
    predicate: impl Fn(TaskStatus) -> bool,
) -> TestResult<videnoa_controller::domain::TaskDetailResponse> {
    wait_for(|| async {
        fixture
            .task(task)
            .await
            .ok()
            .filter(|detail| predicate(detail.task.status))
    })
    .await
}

async fn wait_for<T, Observe, Observed>(mut observe: Observe) -> TestResult<T>
where
    Observe: FnMut() -> Observed,
    Observed: Future<Output = Option<T>>,
{
    tokio::time::timeout(
        crate::mock_videnoa::deadline::eventually(Duration::from_secs(5)),
        async {
            loop {
                if let Some(value) = observe().await {
                    return value;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        },
    )
    .await
    .map_err(|_| std::io::Error::other("timed out waiting for durable runtime state").into())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn authentication_failure_blocks_periodic_probes_until_password_edit() -> TestResult {
    let worker = MockVidenoa::start().await?;
    let credential = uuid::Uuid::new_v4().to_string();
    worker.require_password(&credential).await;
    let fixture = ControllerFixture::start().await?;
    let registered = fixture
        .register_protected_worker(&worker, &uuid::Uuid::new_v4().to_string())
        .await?;
    let failed = wait_for_worker(&fixture, registered.id, |record| {
        record.last_error.is_some()
    })
    .await?;
    assert!(!failed.online);
    assert!(failed.enabled);
    assert_eq!(
        failed.last_error.as_deref(),
        Some("worker authentication failed; check the saved worker password")
    );
    tokio::time::sleep(Duration::from_millis(2_200)).await;
    assert_eq!(worker.authentication_failures(), 1);
    assert_eq!(worker.counters().await.get(Route::Health), 1);
    fixture
        .replace_worker_password(registered.id, &credential)
        .await?;
    let online = wait_for_worker(&fixture, registered.id, |record| record.online).await?;
    assert!(online.version > failed.version);
    assert_eq!(worker.authentication_failures(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forbidden_blocks_but_rate_limit_and_capability_failures_retry() -> TestResult {
    for status in [403, 429, 503] {
        let worker = MockVidenoa::start().await?;
        worker
            .set_fault(Fault::Response(ResponseFault {
                route: Route::Workflows,
                status,
                body: Vec::new(),
            }))
            .await;
        let fixture = ControllerFixture::start().await?;
        let registered = fixture
            .register_worker_without_wait(&worker, "status-probe", true)
            .await?;
        let failed = wait_for_worker(&fixture, registered.id, |record| {
            record.last_error.is_some()
        })
        .await?;
        if status == 403 {
            assert_eq!(
                failed.last_error.as_deref(),
                Some("worker authentication failed; check the saved worker password")
            );
            tokio::time::sleep(Duration::from_millis(2_200)).await;
            assert_eq!(worker.counters().await.get(Route::Workflows), 1);
        } else {
            assert_eq!(
                failed.last_error.as_deref(),
                Some("worker capability refresh failed")
            );
            wait_for_worker(&fixture, registered.id, |record| record.online).await?;
            assert!(worker.counters().await.get(Route::Workflows) >= 2);
        }
        fixture.stop().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn disabled_worker_outage_does_not_freeze_its_tasks() -> TestResult {
    // Given: a disabled worker, drained of new work, with one processing task.
    let mut worker = MockVidenoa::start_persistent().await?;
    let mut fixture = ControllerFixture::start().await?;
    let registered = fixture.register_worker(&worker, "draining").await?;
    let task = fixture.create_task("draining", b"input-video").await?;
    wait_for_task(&fixture, &task, |status| status == TaskStatus::Processing).await?;
    fixture.crash().await?;
    sqlx::query("UPDATE workers SET enabled = 0, version = version + 1 WHERE id = ?")
        .bind(registered.id.to_string())
        .execute(fixture.store.database().pool())
        .await?;
    let reconciler = fixture.reconciler()?;

    // When: the worker stays down for more passes than the health retry bound.
    worker
        .set_offline(crate::mock_videnoa::faults::OfflineMode::ServiceUnavailable)
        .await?;
    let now = chrono::Utc::now();
    for _ in 0..8 {
        reconciler.reconcile_task_id(task.id, now).await?;
    }

    // Then: the outage backs off to a finite deadline instead of an endless defer.
    let exhausted = fixture.store.worker(registered.id).await?.expect("worker");
    assert!(!exhausted.online);
    assert!(exhausted.health_retry_count > 0);
    let deadline = exhausted
        .next_health_check_at
        .expect("a disabled worker keeps a retry deadline");
    assert!(deadline > now);

    // When: the worker answers again after that deadline.
    worker.resume().await?;
    reconciler.reconcile_task_id(task.id, deadline).await?;

    // Then: its health is reset, so the orchestrator keeps advancing its task.
    let recovered = fixture.store.worker(registered.id).await?.expect("worker");
    assert!(recovered.online);
    assert_eq!(recovered.health_retry_count, 0);
    assert_eq!(recovered.last_error, None);
    crate::support::complete_mock_job(&worker, &task, b"enhanced-video").await?;
    let report = reconciler.reconcile_task_id(task.id, deadline).await?;
    assert_eq!(
        report.command_kind(task.id),
        Some(videnoa_controller::recovery::RecoveryCommandKind::Download)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn finished_probe_does_not_hold_the_shutdown_drain() -> TestResult {
    // Given: a health service, polled the way the Controller binary polls it,
    // whose probe of an online worker is held at the health response.
    let worker = MockVidenoa::start_persistent().await?;
    let mut fixture = ControllerFixture::start().await?;
    let registered = fixture.register_worker(&worker, "drain-probe").await?;
    fixture.crash().await?;
    sqlx::query("UPDATE workers SET next_health_check_at_ms = NULL WHERE id = ?")
        .bind(registered.id.to_string())
        .execute(fixture.store.database().pool())
        .await?;
    let health = worker
        .pause(crate::mock_videnoa::checkpoints::Checkpoint::BeforeHealthResponse)
        .await;
    let scheduler = videnoa_controller::scheduler::Scheduler::load(fixture.store.clone())?;
    let shutdown = videnoa_controller::recovery::ShutdownCoordinator::new();
    let service = videnoa_controller::workers::WorkerHealthService::new(
        fixture.store.clone(),
        scheduler.runtime_settings().clone(),
        videnoa_controller::remote::PayloadLimits::new(1024 * 1024, 4096)?,
        shutdown.clone(),
        &videnoa_controller::operations::EventHub::new(),
    );
    let run = service.run();
    tokio::pin!(run);
    tokio::select! {
        result = &mut run => {
            return Err(std::io::Error::other(format!("health service stopped: {result:?}")).into());
        }
        reached = worker.await_checkpoint(&health) => reached?,
    }

    // When: the probe finishes, and shutdown drains without polling the service again.
    worker.release(health).await?;
    let drained = shutdown
        .shutdown(&scheduler, chrono::Utc::now(), Duration::from_secs(3))
        .await;

    // Then: the finished probe released its stage, so the drain completes.
    assert!(
        matches!(
            drained,
            Ok(videnoa_controller::recovery::DrainOutcome::Drained)
        ),
        "{drained:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lowered_health_cadence_still_refreshes_the_catalog() -> TestResult {
    // Given: a health service started with a 3 s cadence against an online worker.
    let worker = MockVidenoa::start_persistent().await?;
    let mut fixture = ControllerFixture::start().await?;
    let registered = fixture.register_worker(&worker, "cadence-change").await?;
    fixture.crash().await?;
    sqlx::query("UPDATE workers SET next_health_check_at_ms = NULL WHERE id = ?")
        .bind(registered.id.to_string())
        .execute(fixture.store.database().pool())
        .await?;
    let scheduler = videnoa_controller::scheduler::Scheduler::load(fixture.store.clone())?;
    let set_health_seconds = |seconds| {
        let scheduler = scheduler.clone();
        let store = fixture.store.clone();
        async move {
            let settings = store.config_manager().settings()?;
            let mut timeouts = settings.timeouts;
            timeouts.health_seconds = seconds;
            scheduler
                .update_settings(videnoa_controller::persistence::SettingsUpdate {
                    expected_version: settings.version,
                    scheduler: settings.scheduler,
                    timeouts,
                    retry: settings.retry,
                    updated_at: chrono::Utc::now(),
                })
                .await?;
            TestResult::Ok(())
        }
    };
    set_health_seconds(3).await?;
    let probed = worker.counters().await.get(Route::Workflows);
    let shutdown = videnoa_controller::recovery::ShutdownCoordinator::new();
    // Kept alive: a closed wakeup channel stops the service.
    let events = videnoa_controller::operations::EventHub::new();
    let service = videnoa_controller::workers::WorkerHealthService::new(
        fixture.store.clone(),
        scheduler.runtime_settings().clone(),
        videnoa_controller::remote::PayloadLimits::new(1024 * 1024, 4096)?,
        shutdown.clone(),
        &events,
    );
    let health = tokio::spawn(service.run());
    wait_for(|| async { (worker.counters().await.get(Route::Workflows) > probed).then_some(()) })
        .await?;

    // When: the operator lowers the cadence, the catalog is fetched once
    // more, and then the worker's catalog changes.
    set_health_seconds(1).await?;
    let probed = worker.counters().await.get(Route::Workflows);
    tokio::time::timeout(Duration::from_secs(10), async {
        while worker.counters().await.get(Route::Workflows) == probed {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| std::io::Error::other("the catalog was not fetched again"))?;
    for route in [Route::Workflows, Route::Presets] {
        worker
            .set_fault(Fault::Response(ResponseFault {
                route,
                status: 200,
                body: b"[]".to_vec(),
            }))
            .await;
    }

    // Then: the cached catalog expires and the changed one is stored.
    let changed = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let record = fixture.store.worker(registered.id).await?.expect("worker");
            if record.capabilities.workflows.is_empty() {
                return TestResult::Ok(record);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| std::io::Error::other("the cached catalog was never refreshed"))??;
    assert!(changed.online);
    shutdown.stop_stage_intake();
    health.await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_health_probes_run_every_health_seconds_not_double() -> TestResult {
    // Given: a health service started with a 2 s cadence against one idle online worker.
    let worker = MockVidenoa::start_persistent().await?;
    let mut fixture = ControllerFixture::start().await?;
    let registered = fixture.register_worker(&worker, "idle-cadence").await?;
    fixture.crash().await?;
    sqlx::query("UPDATE workers SET next_health_check_at_ms = NULL WHERE id = ?")
        .bind(registered.id.to_string())
        .execute(fixture.store.database().pool())
        .await?;
    let scheduler = videnoa_controller::scheduler::Scheduler::load(fixture.store.clone())?;
    let settings = fixture.store.config_manager().settings()?;
    let mut timeouts = settings.timeouts;
    timeouts.health_seconds = 2;
    scheduler
        .update_settings(videnoa_controller::persistence::SettingsUpdate {
            expected_version: settings.version,
            scheduler: settings.scheduler,
            timeouts,
            retry: settings.retry,
            updated_at: chrono::Utc::now(),
        })
        .await?;
    let initial_health = worker.counters().await.get(Route::Health);
    let initial_workflows = worker.counters().await.get(Route::Workflows);
    let shutdown = videnoa_controller::recovery::ShutdownCoordinator::new();
    let events = videnoa_controller::operations::EventHub::new();
    let service = videnoa_controller::workers::WorkerHealthService::new(
        fixture.store.clone(),
        scheduler.runtime_settings().clone(),
        videnoa_controller::remote::PayloadLimits::new(1024 * 1024, 4096)?,
        shutdown.clone(),
        &events,
    );
    let health = tokio::spawn(service.run());

    // When: the initial probe completes and two more cadences elapse.
    wait_for(|| async {
        (worker.counters().await.get(Route::Health) > initial_health).then_some(())
    })
    .await?;
    let after_first_health = worker.counters().await.get(Route::Health);
    let after_first_workflows = worker.counters().await.get(Route::Workflows);
    assert!(after_first_workflows > initial_workflows);

    // Then: two additional health probes and catalog refreshes complete well before 2 x 2 x 2 s.
    tokio::time::timeout(Duration::from_millis(5_800), async {
        loop {
            let counters = worker.counters().await;
            if counters.get(Route::Health) >= after_first_health + 2
                && counters.get(Route::Workflows) >= after_first_workflows + 2
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| {
        std::io::Error::other(
            "idle health probes did not run at the configured health_seconds cadence",
        )
    })?;
    shutdown.stop_stage_intake();
    health.await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_probe_waiting_on_a_silent_worker_releases_its_stage_when_shutdown_starts() -> TestResult
{
    // Given: a health service, polled the way the Controller binary polls it,
    // whose probe of a worker is held at the health response, which the
    // worker never sends.
    let worker = MockVidenoa::start_persistent().await?;
    let mut fixture = ControllerFixture::start().await?;
    let registered = fixture.register_worker(&worker, "silent-probe").await?;
    fixture.crash().await?;
    sqlx::query("UPDATE workers SET next_health_check_at_ms = NULL WHERE id = ?")
        .bind(registered.id.to_string())
        .execute(fixture.store.database().pool())
        .await?;
    let health = worker
        .pause(crate::mock_videnoa::checkpoints::Checkpoint::BeforeHealthResponse)
        .await;
    let scheduler = videnoa_controller::scheduler::Scheduler::load(fixture.store.clone())?;
    // The health request must outlive the drain bound, so only cancellation
    // can end the probe in time.
    let settings = fixture.store.config_manager().settings()?;
    let mut timeouts = settings.timeouts;
    timeouts.health_seconds = 60;
    timeouts.poll_seconds = 60;
    scheduler
        .update_settings(videnoa_controller::persistence::SettingsUpdate {
            expected_version: settings.version,
            scheduler: settings.scheduler,
            timeouts,
            retry: settings.retry,
            updated_at: chrono::Utc::now(),
        })
        .await?;
    let shutdown = videnoa_controller::recovery::ShutdownCoordinator::new();
    let service = videnoa_controller::workers::WorkerHealthService::new(
        fixture.store.clone(),
        scheduler.runtime_settings().clone(),
        videnoa_controller::remote::PayloadLimits::new(1024 * 1024, 4096)?,
        shutdown.clone(),
        &videnoa_controller::operations::EventHub::new(),
    );
    let run = service.run();
    tokio::pin!(run);
    tokio::select! {
        result = &mut run => {
            return Err(std::io::Error::other(format!("health service stopped: {result:?}")).into());
        }
        reached = worker.await_checkpoint(&health) => reached?,
    }

    // When: shutdown drains while the service itself is no longer polled,
    // as the binary does while it waits for the drain.
    let drained = shutdown
        .shutdown(&scheduler, chrono::Utc::now(), Duration::from_secs(3))
        .await;

    // Then: the probe stopped on cancellation and released its stage, and
    // the service returns once polled again.
    assert!(
        matches!(
            drained,
            Ok(videnoa_controller::recovery::DrainOutcome::Drained)
        ),
        "{drained:?}"
    );
    tokio::time::timeout(Duration::from_secs(2), run).await??;
    worker.release(health).await?;
    Ok(())
}
