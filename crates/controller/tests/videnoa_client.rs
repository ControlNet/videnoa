use std::collections::BTreeMap;
use std::error::Error;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

#[path = "mock_videnoa/faults.rs"]
mod harness_faults;
#[path = "mock_videnoa/happy.rs"]
mod harness_happy;
#[path = "mock_videnoa/idempotency.rs"]
mod harness_idempotency;
#[path = "mock_videnoa/restart.rs"]
mod harness_restart;
#[path = "support/mock_videnoa/mod.rs"]
mod mock_videnoa;
#[path = "videnoa_client/upload_activity.rs"]
mod upload_activity;

use mock_videnoa::server::MockVidenoa;
use mock_videnoa::{
    checkpoints::Checkpoint,
    domain::{job_progress, JobStatus as MockJobStatus},
    faults::{Fault, OfflineMode, ResponseFault},
    journal::Route,
};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use videnoa_controller::domain::{
    InvalidWorkflow, SubmissionKey, WorkerApiUrl, WorkflowKind, WorkflowName,
};
use videnoa_controller::remote::{
    sibling_output_path, CacheInvalidation, CapabilityCache, Compatibility, CompatibilityEntry,
    CompatibilityEvidence, ErrorCode, FileApiPath, MonotonicClock, PayloadLimits, RemoteTimeouts,
    RunOutcome, RunValidation, VidenoaClient, VidenoaClientError,
};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

const JSON_LIMIT: usize = 1024 * 1024;
const CHUNK_BYTES: usize = 4 * 1024;

fn test_client(
    server: &MockVidenoa,
    request: Duration,
    stall: Duration,
    json_bytes: usize,
) -> TestResult<VidenoaClient> {
    let base_url = WorkerApiUrl::parse(server.base_url())?;
    let timeouts = RemoteTimeouts::new(Duration::from_secs(2), request, stall)?;
    let limits = PayloadLimits::new(json_bytes, CHUNK_BYTES)?;
    Ok(VidenoaClient::new(base_url, timeouts, limits)?)
}

#[tokio::test]
async fn capabilities_merge_workflows_and_presets_when_interfaces_are_compatible() -> TestResult {
    // Given: a real TCP Videnoa endpoint and bounded client configuration.
    let server = MockVidenoa::start().await?;
    let base_url = WorkerApiUrl::parse(server.base_url())?;
    let timeouts = RemoteTimeouts::new(
        Duration::from_secs(2),
        Duration::from_secs(5),
        Duration::from_secs(1),
    )?;
    let limits = PayloadLimits::new(1024 * 1024, 8 * 1024)?;
    let client = VidenoaClient::new(base_url, timeouts, limits)?;

    // When: health and workflow capabilities are fetched from the real socket.
    let health = client.health().await?;
    let capabilities = client.capabilities().await?;

    // Then: both catalogs are merged and only exact input/output Path interfaces are eligible.
    assert!(health.is_healthy());
    assert_eq!(
        capabilities.compatibility(&WorkflowName::new("eligible-workflow.json")),
        Some(Compatibility::Eligible)
    );
    assert_eq!(
        capabilities
            .entry(&WorkflowName::new("eligible-workflow.json"))
            .map(|entry| entry.kind),
        Some(WorkflowKind::Workflow)
    );
    assert_eq!(
        capabilities.compatibility(&WorkflowName::new("eligible-preset")),
        Some(Compatibility::Eligible)
    );
    assert_eq!(
        capabilities.compatibility(&WorkflowName::new("00000000-0000-4000-8000-000000000042")),
        Some(Compatibility::Eligible)
    );
    assert_eq!(
        capabilities.compatibility(&WorkflowName::new("missing-path.json")),
        Some(Compatibility::Incompatible)
    );
    assert_eq!(
        capabilities.compatibility(&WorkflowName::new("wrong-path-type.json")),
        Some(Compatibility::Incompatible)
    );
    assert_eq!(
        capabilities.compatibility(&WorkflowName::new("no-interface.json")),
        Some(Compatibility::Incompatible)
    );
    let interface_requests: Vec<_> = server
        .journal()
        .await
        .into_iter()
        .filter(|entry| entry.route == Route::Interface)
        .map(|entry| entry.path)
        .collect();
    assert_eq!(interface_requests.len(), 3);
    assert!(interface_requests
        .iter()
        .any(|path| path.ends_with("/eligible-workflow.json/interface")));
    assert!(interface_requests
        .iter()
        .all(|path| !path.ends_with("/eligible-preset/interface")));
    assert!(interface_requests
        .iter()
        .all(|path| !path.ends_with("/00000000-0000-4000-8000-000000000042/interface")));
    Ok(())
}

#[tokio::test]
async fn capabilities_load_when_a_newer_worker_adds_response_fields() -> TestResult {
    // Given: a Worker whose health, workflow and preset responses carry fields
    // this Controller does not know, including an extra key on an interface port.
    let server = MockVidenoa::start().await?;
    let client = test_client(
        &server,
        Duration::from_secs(5),
        Duration::from_secs(1),
        JSON_LIMIT,
    )?;
    for (route, body) in [
        (
            Route::Health,
            serde_json::json!({"status": "ok", "version": "9.9.9"}),
        ),
        (
            Route::Workflows,
            serde_json::json!([{
                "filename": "eligible-workflow.json",
                "name": "Eligible",
                "description": "",
                "workflow": {},
                "has_interface": true,
                "validation": {"valid": true},
            }]),
        ),
        (
            Route::Presets,
            serde_json::json!([{
                "id": "eligible-preset",
                "name": "Eligible preset",
                "description": "",
                "builtin": true,
                "workflow": {"interface": {
                    "inputs": [
                        {"name": "input", "port_type": "Path", "label": "Source"},
                        {"name": "output", "port_type": "Path"},
                    ],
                    "outputs": [],
                    "notes": "added later",
                }},
            }]),
        ),
    ] {
        server
            .set_fault(Fault::Response(ResponseFault {
                route,
                status: 200,
                body: serde_json::to_vec(&body)?,
            }))
            .await;
        // Each one-shot fault is consumed by its own request below.
        match route {
            Route::Health => assert!(client.health().await?.is_healthy()),
            Route::Workflows => assert_eq!(client.workflows().await?.len(), 1),
            _ => {}
        }
    }

    // When: the catalog is refreshed against those responses.
    let capabilities = client.capabilities().await?;

    // Then: the unknown fields are ignored and both entries stay eligible.
    assert_eq!(
        capabilities.compatibility(&WorkflowName::new("eligible-preset")),
        Some(Compatibility::Eligible)
    );
    assert_eq!(
        capabilities.compatibility(&WorkflowName::new("eligible-workflow.json")),
        Some(Compatibility::Eligible)
    );
    Ok(())
}

#[tokio::test]
async fn run_validation_distinguishes_valid_invalid_and_unsupported() -> TestResult {
    // Given: a Worker that knows the workflow, and one broken preset.
    let server = MockVidenoa::start().await?;
    let client = test_client(
        &server,
        Duration::from_secs(5),
        Duration::from_secs(1),
        JSON_LIMIT,
    )?;
    let workflow = WorkflowName::new("eligible-workflow.json");
    let preset = WorkflowName::new("eligible-preset");
    server
        .set_fault(Fault::InvalidWorkflow {
            name: "eligible-preset".to_owned(),
            error: "workflow validation failed: unknown node type 'Blur'".to_owned(),
        })
        .await;

    // When / Then: a valid saved workflow is checked by its run name.
    assert_eq!(client.validate_run(&workflow).await?, RunValidation::Valid);
    let request = server
        .journal()
        .await
        .into_iter()
        .find(|entry| entry.route == Route::RunValidate)
        .expect("validation request is journaled");
    assert_eq!(
        serde_json::from_slice::<Value>(&request.body)?,
        serde_json::json!({"workflow_name": "eligible-workflow"})
    );
    // The Worker's 400 reason is kept, bounded like a rejected run.
    assert_eq!(
        client.validate_run(&preset).await?,
        RunValidation::Invalid {
            reason: "workflow validation failed: unknown node type 'Blur'".to_owned()
        }
    );
    // A Worker without the route answers 404: validity is unknown.
    server
        .set_fault(Fault::Response(ResponseFault {
            route: Route::RunValidate,
            status: 404,
            body: br#"{"error":"api endpoint not found: /api/run/validate"}"#.to_vec(),
        }))
        .await;
    assert_eq!(
        client.validate_run(&workflow).await?,
        RunValidation::Unknown
    );
    Ok(())
}

#[tokio::test]
async fn capabilities_exclude_workflows_the_worker_would_reject() -> TestResult {
    // Given: a Worker whose eligible preset fails its own run validation.
    let server = MockVidenoa::start().await?;
    let client = test_client(
        &server,
        Duration::from_secs(5),
        Duration::from_secs(1),
        JSON_LIMIT,
    )?;
    server
        .set_fault(Fault::InvalidWorkflow {
            name: "eligible-preset".to_owned(),
            error: "workflow validation failed: unknown node type 'Blur'".to_owned(),
        })
        .await;

    // When: the catalog is refreshed.
    let capabilities = client.capabilities().await?;

    // Then: the broken preset is not schedulable and carries the Worker's reason.
    assert_eq!(
        capabilities.compatibility(&WorkflowName::new("eligible-preset")),
        Some(Compatibility::Incompatible)
    );
    assert_eq!(
        capabilities.invalid_workflows(),
        vec![InvalidWorkflow {
            name: WorkflowName::new("eligible-preset"),
            kind: WorkflowKind::Preset,
            reason: "workflow validation failed: unknown node type 'Blur'".to_owned(),
        }]
    );
    assert_eq!(
        capabilities.compatibility(&WorkflowName::new("eligible-workflow.json")),
        Some(Compatibility::Eligible)
    );
    // Only interface-eligible entries are validated.
    let validated = server
        .journal()
        .await
        .into_iter()
        .filter(|entry| entry.route == Route::RunValidate)
        .count();
    assert_eq!(validated, capabilities.eligible_workflows().len() + 1);
    Ok(())
}

#[tokio::test]
async fn capabilities_keep_workflows_eligible_when_validation_is_unavailable() -> TestResult {
    // Given: an older Worker without the route, then a Worker whose
    // validation fails for reasons unrelated to the workflow.
    let server = MockVidenoa::start().await?;
    let client = test_client(
        &server,
        Duration::from_secs(5),
        Duration::from_secs(1),
        JSON_LIMIT,
    )?;
    let eligible = client.capabilities().await?.eligible_workflows();
    for status in [404, 500, 401] {
        for _ in &eligible {
            server
                .set_fault(Fault::Response(ResponseFault {
                    route: Route::RunValidate,
                    status,
                    body: br#"{"error":"unavailable"}"#.to_vec(),
                }))
                .await;
        }

        // When: the catalog is refreshed.
        let capabilities = client.capabilities().await?;

        // Then: nothing is excluded on missing evidence.
        assert_eq!(capabilities.eligible_workflows(), eligible, "HTTP {status}");
        assert!(capabilities.invalid_workflows().is_empty(), "HTTP {status}");
    }
    Ok(())
}

#[tokio::test]
async fn a_malformed_preset_is_listed_invalid_without_hiding_the_others() -> TestResult {
    // Given: a Worker whose preset listing mixes a readable preset, one with
    // an unreadable interface, and one without an id.
    let server = MockVidenoa::start().await?;
    let client = test_client(
        &server,
        Duration::from_secs(5),
        Duration::from_secs(1),
        JSON_LIMIT,
    )?;
    server
        .set_fault(Fault::Response(ResponseFault {
            route: Route::Presets,
            status: 200,
            body: serde_json::to_vec(&serde_json::json!([
                {
                    "id": "eligible-preset",
                    "name": "Eligible preset",
                    "description": "",
                    "workflow": {"interface": {
                        "inputs": [
                            {"name": "input", "port_type": "Path"},
                            {"name": "output", "port_type": "Path"},
                        ],
                        "outputs": [],
                    }},
                },
                {
                    "id": "broken-preset",
                    "name": "Broken preset",
                    "description": "",
                    "workflow": {"interface": {"inputs": "input", "outputs": []}},
                },
                {"name": "Preset without an id"},
            ]))?,
        }))
        .await;

    // When: the catalog is refreshed.
    let capabilities = client.capabilities().await?;

    // Then: only the broken preset is excluded, with a reason, and the rest
    // of the catalog is intact.
    assert_eq!(
        capabilities.compatibility(&WorkflowName::new("eligible-preset")),
        Some(Compatibility::Eligible)
    );
    assert_eq!(
        capabilities.compatibility(&WorkflowName::new("eligible-workflow.json")),
        Some(Compatibility::Eligible)
    );
    assert_eq!(
        capabilities.compatibility(&WorkflowName::new("broken-preset")),
        Some(Compatibility::Incompatible)
    );
    assert_eq!(
        capabilities.invalid_workflows(),
        vec![InvalidWorkflow {
            name: WorkflowName::new("broken-preset"),
            kind: WorkflowKind::Preset,
            reason: "the worker lists this preset in a form this Controller cannot read".to_owned(),
        }]
    );
    Ok(())
}

#[tokio::test]
async fn a_malformed_workflow_interface_is_listed_invalid_without_hiding_the_others() -> TestResult
{
    // Given: a Worker whose saved workflow listing has an unreadable entry
    // and whose first interface reply is unreadable.
    let server = MockVidenoa::start().await?;
    let client = test_client(
        &server,
        Duration::from_secs(5),
        Duration::from_secs(1),
        JSON_LIMIT,
    )?;
    server
        .set_fault(Fault::Response(ResponseFault {
            route: Route::Workflows,
            status: 200,
            body: serde_json::to_vec(&serde_json::json!([
                {
                    "filename": "eligible-workflow.json",
                    "name": "Eligible",
                    "description": "",
                    "workflow": {},
                    "has_interface": true,
                },
                {
                    "filename": "broken-listing.json",
                    "name": "Broken listing",
                    "description": "",
                    "workflow": {},
                    "has_interface": "yes",
                },
                {
                    "filename": "other-workflow.json",
                    "name": "Other",
                    "description": "",
                    "workflow": {},
                    "has_interface": false,
                },
            ]))?,
        }))
        .await;
    server
        .set_fault(Fault::Response(ResponseFault {
            route: Route::Interface,
            status: 200,
            body: br#"{"inputs":"input"}"#.to_vec(),
        }))
        .await;

    // When: the catalog is refreshed.
    let capabilities = client.capabilities().await?;

    // Then: both unreadable workflows are invalid with a reason and the
    // presets are untouched.
    assert_eq!(
        capabilities.compatibility(&WorkflowName::new("other-workflow.json")),
        Some(Compatibility::Incompatible)
    );
    assert_eq!(
        capabilities.compatibility(&WorkflowName::new("eligible-preset")),
        Some(Compatibility::Eligible)
    );
    assert_eq!(
        capabilities.invalid_workflows(),
        vec![
            InvalidWorkflow {
                name: WorkflowName::new("broken-listing.json"),
                kind: WorkflowKind::Workflow,
                reason: "the worker lists this workflow in a form this Controller cannot read"
                    .to_owned(),
            },
            InvalidWorkflow {
                name: WorkflowName::new("eligible-workflow.json"),
                kind: WorkflowKind::Workflow,
                reason: "the worker reports an interface this Controller cannot read".to_owned(),
            },
        ]
    );
    Ok(())
}

#[tokio::test]
async fn a_per_workflow_4xx_interface_error_lists_only_that_workflow_invalid() -> TestResult {
    // Given: a Worker whose first workflow's interface route returns a per-workflow 4xx
    // while another workflow and the presets are healthy.
    let server = MockVidenoa::start().await?;
    let client = test_client(
        &server,
        Duration::from_secs(5),
        Duration::from_secs(1),
        JSON_LIMIT,
    )?;
    for status in [400, 409, 422] {
        server
            .set_fault(Fault::Response(ResponseFault {
                route: Route::Workflows,
                status: 200,
                body: serde_json::to_vec(&serde_json::json!([
                    {
                        "filename": "broken-interface.json",
                        "name": "Broken",
                        "description": "",
                        "workflow": {},
                        "has_interface": true,
                    },
                    {
                        "filename": "eligible-workflow.json",
                        "name": "Eligible",
                        "description": "",
                        "workflow": {},
                        "has_interface": true,
                    },
                ]))?,
            }))
            .await;
        server
            .set_fault(Fault::Response(ResponseFault {
                route: Route::Interface,
                status,
                body: br#"{"error":"invalid JSON"}"#.to_vec(),
            }))
            .await;

        // When: the catalog is refreshed.
        let capabilities = client.capabilities().await?;

        // Then: only the failing workflow is invalid and the rest of the catalog loads.
        assert_eq!(
            capabilities.compatibility(&WorkflowName::new("broken-interface.json")),
            Some(Compatibility::Incompatible),
            "HTTP {status}"
        );
        assert_eq!(
            capabilities.compatibility(&WorkflowName::new("eligible-workflow.json")),
            Some(Compatibility::Eligible),
            "HTTP {status}"
        );
        assert_eq!(
            capabilities.compatibility(&WorkflowName::new("eligible-preset")),
            Some(Compatibility::Eligible),
            "HTTP {status}"
        );
        assert_eq!(
            capabilities.invalid_workflows(),
            vec![InvalidWorkflow {
                name: WorkflowName::new("broken-interface.json"),
                kind: WorkflowKind::Workflow,
                reason: "the worker rejected this workflow's interface request".to_owned(),
            }],
            "HTTP {status}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn worker_level_errors_on_workflow_interface_still_fail_capabilities() -> TestResult {
    // Given: a Worker whose workflow interface route fails with worker-level errors.
    let server = MockVidenoa::start().await?;
    let client = test_client(
        &server,
        Duration::from_secs(5),
        Duration::from_secs(1),
        JSON_LIMIT,
    )?;
    for (status, expected) in [
        (
            401,
            VidenoaClientError::ClientStatus {
                status: 401,
                reason: None,
                code: None,
            },
        ),
        (
            403,
            VidenoaClientError::ClientStatus {
                status: 403,
                reason: None,
                code: None,
            },
        ),
        (429, VidenoaClientError::RateLimited),
        (503, VidenoaClientError::ServerStatus { status: 503 }),
    ] {
        server
            .set_fault(Fault::Response(ResponseFault {
                route: Route::Interface,
                status,
                body: Vec::new(),
            }))
            .await;

        // When / Then: worker-level failures still abort capability refresh.
        let error = client
            .capabilities()
            .await
            .expect_err("worker-level status must fail capabilities");
        assert_eq!(error, expected, "HTTP {status}");
    }
    Ok(())
}

#[tokio::test]
async fn a_preset_shadowed_by_a_saved_workflow_is_invalid() -> TestResult {
    // Given: a Worker with a saved workflow `eligible-workflow.json` and a
    // preset `eligible-workflow`, which `/api/run` resolves to the workflow.
    let server = MockVidenoa::start().await?;
    let client = test_client(
        &server,
        Duration::from_secs(5),
        Duration::from_secs(1),
        JSON_LIMIT,
    )?;
    server
        .set_fault(Fault::Response(ResponseFault {
            route: Route::Presets,
            status: 200,
            body: serde_json::to_vec(&serde_json::json!([
                {
                    "id": "eligible-workflow",
                    "name": "Shadowed preset",
                    "description": "",
                    "workflow": {"interface": {
                        "inputs": [
                            {"name": "input", "port_type": "Path"},
                            {"name": "output", "port_type": "Path"},
                        ],
                        "outputs": [],
                    }},
                },
            ]))?,
        }))
        .await;

    // When: the catalog is refreshed.
    let capabilities = client.capabilities().await?;

    // Then: the preset cannot be scheduled, because a task for it would run
    // the saved workflow; the saved workflow itself still runs as named.
    assert_eq!(
        capabilities.compatibility(&WorkflowName::new("eligible-workflow")),
        Some(Compatibility::Incompatible)
    );
    assert_eq!(
        capabilities.compatibility(&WorkflowName::new("eligible-workflow.json")),
        Some(Compatibility::Eligible)
    );
    assert_eq!(
        capabilities.invalid_workflows(),
        vec![InvalidWorkflow {
            name: WorkflowName::new("eligible-workflow"),
            kind: WorkflowKind::Preset,
            reason: "a saved workflow with the same name runs instead of this preset; rename that workflow on the worker".to_owned(),
        }]
    );
    Ok(())
}

#[tokio::test]
async fn a_preset_shadowed_by_a_saved_workflow_differing_only_in_case_is_invalid() -> TestResult {
    // Given: a saved workflow `eligible-workflow.json` and a preset
    // `Eligible-Workflow`. A Worker on a case-insensitive file system (Windows)
    // finds the saved workflow for either spelling, so it runs in the preset's place.
    let server = MockVidenoa::start().await?;
    let client = test_client(
        &server,
        Duration::from_secs(5),
        Duration::from_secs(1),
        JSON_LIMIT,
    )?;
    server
        .set_fault(Fault::Response(ResponseFault {
            route: Route::Presets,
            status: 200,
            body: serde_json::to_vec(&serde_json::json!([
                {
                    "id": "Eligible-Workflow",
                    "name": "Shadowed preset",
                    "description": "",
                    "workflow": {"interface": {
                        "inputs": [
                            {"name": "input", "port_type": "Path"},
                            {"name": "output", "port_type": "Path"},
                        ],
                        "outputs": [],
                    }},
                },
            ]))?,
        }))
        .await;

    // When: the catalog is refreshed.
    let capabilities = client.capabilities().await?;

    // Then: the preset cannot be scheduled.
    assert_eq!(
        capabilities.compatibility(&WorkflowName::new("Eligible-Workflow")),
        Some(Compatibility::Incompatible)
    );
    assert_eq!(
        capabilities.compatibility(&WorkflowName::new("eligible-workflow.json")),
        Some(Compatibility::Eligible)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_lifecycle_streams_files_and_preserves_workflow_paths() -> TestResult {
    // Given: payloads larger than the configured client chunk and a tracked streaming reader.
    let server = MockVidenoa::start().await?;
    let client = test_client(
        &server,
        Duration::from_secs(5),
        Duration::from_secs(1),
        JSON_LIMIT,
    )?;
    let input: Vec<u8> = (0_u8..=250).cycle().take(CHUNK_BYTES * 5 + 137).collect();
    let read_calls = Arc::new(AtomicUsize::new(0));
    let max_read = Arc::new(AtomicUsize::new(0));
    let reader = TrackedReader::new(
        input.clone(),
        Arc::clone(&read_calls),
        Arc::clone(&max_read),
    );
    let input_path = FileApiPath::parse("task-008/input.mkv")?;

    // When: upload, keyed run, poll, download, stat, cleanup, and cancel use the real TCP API.
    let uploaded = client
        .upload(&input_path, u64::try_from(input.len())?, reader)
        .await?;
    let output_workflow_path = sibling_output_path(&uploaded.path, "output.mp4")?;
    let mut params = BTreeMap::new();
    params.insert(
        "input".to_owned(),
        Value::String(uploaded.path.as_str().to_owned()),
    );
    params.insert(
        "output".to_owned(),
        Value::String(output_workflow_path.as_str().to_owned()),
    );
    let submission_key: SubmissionKey = "00000000-0000-4000-8000-000000000808".parse()?;
    let submission = client
        .run(
            &WorkflowName::new("eligible-workflow.json"),
            submission_key,
            &params,
        )
        .await?;
    server
        .set_job(
            &submission.receipt.id.to_string(),
            MockJobStatus::Running,
            Some(job_progress(7, Some(20), 3.5, Some(4.0))),
        )
        .await?;
    let running = client.job(submission.receipt.id).await?;
    let output = (0_u8..=127)
        .cycle()
        .take(CHUNK_BYTES * 6 + 19)
        .collect::<Vec<_>>();
    server
        .complete_job(
            &submission.receipt.id.to_string(),
            "task-008/output.mp4",
            &output,
        )
        .await?;
    let output_path = FileApiPath::parse("task-008/output.mp4")?;
    let mut writer = TrackedWriter::default();
    let downloaded = client.download(&output_path, &mut writer).await?;
    let stat = client.stat(&output_path).await?;
    client.delete_file(&FileApiPath::parse("task-008")?).await?;
    let cancel_key: SubmissionKey = "00000000-0000-4000-8000-000000000809".parse()?;
    let cancel = client
        .run(
            &WorkflowName::new("eligible-preset"),
            cancel_key,
            &BTreeMap::new(),
        )
        .await?;
    client.cancel_job(cancel.receipt.id).await?;

    // Then: paths stay byte-exact, transfers are multi-chunk, and the keyed header reaches the wire.
    assert_eq!(submission.outcome, RunOutcome::Created);
    assert_eq!(
        running.status,
        videnoa_controller::remote::JobStatus::Running
    );
    assert_eq!(
        uploaded.path.as_str(),
        "../mock-worker/workspace/task-008/input.mkv"
    );
    assert_eq!(
        output_workflow_path.as_str(),
        "../mock-worker/workspace/task-008/output.mp4"
    );
    assert!(read_calls.load(Ordering::SeqCst) > 1);
    assert!(max_read.load(Ordering::SeqCst) <= CHUNK_BYTES);
    assert_eq!(writer.bytes, output);
    assert!(writer.write_calls > 1);
    assert!(writer.max_write <= 8 * 1024);
    assert_eq!(downloaded.bytes, u64::try_from(writer.bytes.len())?);
    assert_eq!(stat.size, downloaded.bytes);
    let journal = server.journal().await;
    let run = journal
        .iter()
        .find(|entry| entry.route == Route::Run)
        .ok_or_else(|| std::io::Error::other("run journal entry missing"))?;
    assert!(run
        .headers
        .iter()
        .any(|header| header.name == "idempotency-key"));
    Ok(())
}

#[tokio::test]
async fn json_and_status_failures_are_bounded_typed_and_redacted() -> TestResult {
    // Given: scripted health responses spanning every stable status class and unsafe JSON bodies.
    let server = MockVidenoa::start().await?;
    let client = test_client(&server, Duration::from_secs(5), Duration::from_secs(1), 32)?;
    let cases = [
        (404, VidenoaClientError::NotFound),
        (409, VidenoaClientError::Conflict),
        (429, VidenoaClientError::RateLimited),
        (
            418,
            VidenoaClientError::ClientStatus {
                status: 418,
                reason: None,
                code: None,
            },
        ),
        (503, VidenoaClientError::ServerStatus { status: 503 }),
    ];

    // When/Then: each status maps without reflecting any response body.
    for (status, expected) in cases {
        server
            .set_fault(Fault::Response(ResponseFault {
                route: Route::Health,
                status,
                body: b"sensitive-marker".to_vec(),
            }))
            .await;
        let error = client
            .health()
            .await
            .expect_err("scripted status must fail");
        assert_eq!(error, expected);
        assert!(!format!("{error:?}").contains("sensitive-marker"));
    }
    server
        .set_fault(Fault::Response(ResponseFault {
            route: Route::Health,
            status: 200,
            body: b"{not-json".to_vec(),
        }))
        .await;
    assert_eq!(
        client.health().await.expect_err("malformed JSON must fail"),
        VidenoaClientError::MalformedPayload
    );
    server
        .set_fault(Fault::Response(ResponseFault {
            route: Route::Health,
            status: 200,
            body: vec![b' '; 33],
        }))
        .await;
    assert_eq!(
        client.health().await.expect_err("oversized JSON must fail"),
        VidenoaClientError::OversizedPayload { limit: 32 }
    );
    assert_eq!(
        client
            .workflow_interface(&WorkflowName::new("unknown"))
            .await
            .expect_err("unknown interface must fail"),
        VidenoaClientError::NotFound
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn transfers_can_exceed_the_poll_request_timeout() -> TestResult {
    // Test-only TCP worker and synthetic bytes; no production media is transferred.
    let server = MockVidenoa::start().await?;
    let client = test_client(
        &server,
        Duration::from_millis(75),
        Duration::from_secs(2),
        JSON_LIMIT,
    )?;
    let path = FileApiPath::parse("slow-transfer/input.bin")?;
    let upload_ticket = server.pause(Checkpoint::BeforeAcceptingUpload).await;
    let upload_client = client.clone();
    let upload_path = path.clone();
    let uploading = tokio::spawn(async move {
        upload_client
            .upload(&upload_path, 4, std::io::Cursor::new(vec![1_u8, 2, 3, 4]))
            .await
    });
    server.await_checkpoint(&upload_ticket).await?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    server.release(upload_ticket).await?;
    assert_eq!(uploading.await??.size, 4);

    for checkpoint in [Checkpoint::BeforeDownloadBody, Checkpoint::MidDownloadBody] {
        let ticket = server.pause(checkpoint).await;
        let download_client = client.clone();
        let download_path = path.clone();
        let downloading = tokio::spawn(async move {
            let mut writer = TrackedWriter::default();
            download_client
                .download(&download_path, &mut writer)
                .await?;
            Ok::<_, VidenoaClientError>(writer.bytes)
        });
        server.await_checkpoint(&ticket).await?;
        tokio::time::sleep(Duration::from_millis(200)).await;
        server.release(ticket).await?;
        assert_eq!(downloading.await??, vec![1_u8, 2, 3, 4]);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn upload_response_headers_stall_after_body_eof() -> TestResult {
    let server = MockVidenoa::start().await?;
    let client = test_client(
        &server,
        Duration::from_secs(2),
        Duration::from_millis(100),
        JSON_LIMIT,
    )?;
    let path = FileApiPath::parse("timed-transfer/input.bin")?;
    let ticket = server.pause(Checkpoint::AfterUploadBytesAccepted).await;
    let uploading = tokio::spawn(async move {
        client
            .upload(&path, 4, std::io::Cursor::new(vec![1_u8, 2, 3, 4]))
            .await
    });
    server.await_checkpoint(&ticket).await?;
    let result = uploading.await?;
    server.release(ticket).await?;
    assert_eq!(result, Err(VidenoaClientError::Stall));
    Ok(())
}

#[tokio::test]
async fn rejected_run_carries_only_the_bounded_worker_reason() -> TestResult {
    // Given: a Worker that rejects submissions with its JSON error envelope.
    let server = MockVidenoa::start().await?;
    let client = test_client(
        &server,
        Duration::from_secs(5),
        Duration::from_secs(1),
        JSON_LIMIT,
    )?;
    let params = BTreeMap::new();
    let workflow = WorkflowName::new("eligible-workflow.json");
    let long_reason = "x".repeat(5000);
    let cases: [(u16, Vec<u8>, Option<String>); 6] = [
        (
            400,
            br#"{"error":"workflow validation failed: node 'output' missing required input port 'output_path'"}"#.to_vec(),
            Some(
                "workflow validation failed: node 'output' missing required input port 'output_path'"
                    .to_owned(),
            ),
        ),
        (
            400,
            br#"{"error":"line one\nline two\u001b[31m","code":"x"}"#.to_vec(),
            Some("line one line two [31m".to_owned()),
        ),
        (
            400,
            format!(r#"{{"error":"{long_reason}"}}"#).into_bytes(),
            Some(format!("{}…", &long_reason[..1024])),
        ),
        (400, br#"{"error":"   "}"#.to_vec(), None),
        (400, b"sensitive-marker".to_vec(), None),
        (401, br#"{"error":"sensitive-marker"}"#.to_vec(), None),
    ];

    for (index, (status, body, reason)) in cases.into_iter().enumerate() {
        server
            .set_fault(Fault::Response(ResponseFault {
                route: Route::Run,
                status,
                body,
            }))
            .await;
        let key: SubmissionKey = format!("00000000-0000-4000-8000-0000000009{index:02}").parse()?;

        // When: the Controller submits.
        let error = client
            .run(&workflow, key, &params)
            .await
            .expect_err("scripted rejection must fail");

        // Then: only a 400's JSON `error` text survives, cleaned and bounded;
        // raw bodies and other statuses stay redacted.
        assert_eq!(
            error,
            VidenoaClientError::ClientStatus {
                status,
                reason: reason.clone(),
                code: None,
            },
            "case {index}"
        );
        match reason {
            Some(reason) => assert!(error.to_string().ends_with(&format!(": {reason}"))),
            None => assert!(!format!("{error:?} {error}").contains("sensitive-marker")),
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_rejected_run_is_classified_by_its_code_before_its_status() -> TestResult {
    // Given: a protocol-2 Worker that answers runs with coded rejections.
    let server = MockVidenoa::start().await?;
    let client = test_client(
        &server,
        Duration::from_secs(5),
        Duration::from_secs(1),
        JSON_LIMIT,
    )?;
    let params = BTreeMap::new();
    let workflow = WorkflowName::new("eligible-workflow.json");
    let unreadable = "failed to read workflow: Permission denied (os error 13)";
    let cases = [
        // A 500 that retrying cannot fix is a rejection, with its reason.
        (
            500,
            format!(r#"{{"error":"{unreadable}","code":"workflow_unreadable"}}"#),
            VidenoaClientError::ClientStatus {
                status: 500,
                reason: Some(unreadable.to_owned()),
                code: Some(ErrorCode::WorkflowUnreadable),
            },
        ),
        (
            404,
            r#"{"error":"workflow not found: gone","code":"workflow_not_found"}"#.to_owned(),
            VidenoaClientError::ClientStatus {
                status: 404,
                reason: Some("workflow not found: gone".to_owned()),
                code: Some(ErrorCode::WorkflowNotFound),
            },
        ),
        // A full queue or a shutdown is worth retrying whatever the status.
        (
            503,
            r#"{"error":"job queue is full","code":"queue_full"}"#.to_owned(),
            VidenoaClientError::ServerStatus { status: 503 },
        ),
        (
            503,
            r#"{"error":"worker is shutting down","code":"shutting_down"}"#.to_owned(),
            VidenoaClientError::ServerStatus { status: 503 },
        ),
        // Without a known code the status decides, as with protocol 1.
        (
            500,
            r#"{"error":"boom","code":"added_by_a_newer_worker"}"#.to_owned(),
            VidenoaClientError::ServerStatus { status: 500 },
        ),
        (
            404,
            r#"{"error":"api endpoint not found"}"#.to_owned(),
            VidenoaClientError::NotFound,
        ),
        // The Worker cannot parse this Controller's request at all.
        (
            422,
            "Failed to deserialize the JSON body".to_owned(),
            VidenoaClientError::ClientStatus {
                status: 422,
                reason: Some(
                    "the worker cannot read this Controller's run request; update the worker"
                        .to_owned(),
                ),
                code: None,
            },
        ),
    ];
    for (index, (status, body, expected)) in cases.into_iter().enumerate() {
        server
            .set_fault(Fault::Response(ResponseFault {
                route: Route::Run,
                status,
                body: body.into_bytes(),
            }))
            .await;
        let key: SubmissionKey = format!("00000000-0000-4000-8000-0000000008{index:02}").parse()?;

        // When: the Controller submits.
        let error = client
            .run(&workflow, key, &params)
            .await
            .expect_err("scripted rejection must fail");

        // Then: a known code decides retryability; the status is the fallback.
        assert_eq!(error, expected, "case {index}");
    }
    Ok(())
}

#[tokio::test]
async fn run_validation_reads_the_same_codes() -> TestResult {
    let server = MockVidenoa::start().await?;
    let client = test_client(
        &server,
        Duration::from_secs(5),
        Duration::from_secs(1),
        JSON_LIMIT,
    )?;
    let workflow = WorkflowName::new("eligible-workflow.json");
    // A missing workflow is invalid, while a bare 404 still means a Worker
    // without the route (covered with the other validation answers).
    server
        .set_fault(Fault::Response(ResponseFault {
            route: Route::RunValidate,
            status: 404,
            body: br#"{"error":"workflow not found: gone","code":"workflow_not_found"}"#.to_vec(),
        }))
        .await;
    assert_eq!(
        client.validate_run(&workflow).await?,
        RunValidation::Invalid {
            reason: "workflow not found: gone".to_owned()
        }
    );
    server
        .set_fault(Fault::Response(ResponseFault {
            route: Route::RunValidate,
            status: 422,
            body: b"Failed to deserialize the JSON body".to_vec(),
        }))
        .await;
    assert_eq!(
        client.validate_run(&workflow).await?,
        RunValidation::Invalid {
            reason: "the worker cannot read this Controller's run request; update the worker"
                .to_owned()
        }
    );
    Ok(())
}

#[tokio::test]
async fn cancelling_a_submission_key_reads_no_stray_answer_as_not_accepted() -> TestResult {
    // Given: a protocol-2 Worker with one accepted keyed run.
    let server = MockVidenoa::start().await?;
    let client = test_client(
        &server,
        Duration::from_secs(5),
        Duration::from_secs(1),
        JSON_LIMIT,
    )?;
    let params = BTreeMap::new();
    let workflow = WorkflowName::new("eligible-workflow.json");
    let accepted: SubmissionKey = "00000000-0000-4000-8000-000000000a01".parse()?;
    let job = client.run(&workflow, accepted, &params).await?.receipt.id;

    // When: the Controller cancels that key and an unseen one.
    let found = client.cancel_submission_key(accepted).await?;
    let fenced: SubmissionKey = "00000000-0000-4000-8000-000000000a02".parse()?;
    let unseen = client.cancel_submission_key(fenced).await?;

    // Then: the accepted key answers its job, and the unseen key refuses runs.
    assert_eq!(found.map(|receipt| receipt.id), Some(job));
    assert!(unseen.is_none());
    assert_eq!(
        client
            .run(&workflow, fenced, &params)
            .await
            .expect_err("a cancelled key refuses the run"),
        VidenoaClientError::Conflict
    );

    // And: no other answer, a coded 404 included, reads as "not accepted".
    let reason = "host 'nas.local' is not allowed; add it to the worker's allowed hosts";
    let cases = [
        (
            404,
            br#"{"error":"not_found"}"#.to_vec(),
            VidenoaClientError::UnexpectedStatus { status: 404 },
        ),
        (
            404,
            br#"{"error":"no job","code":"job_not_found"}"#.to_vec(),
            VidenoaClientError::UnexpectedStatus { status: 404 },
        ),
        (
            302,
            Vec::new(),
            VidenoaClientError::UnexpectedStatus { status: 302 },
        ),
        (
            503,
            br#"{"error":"proxy"}"#.to_vec(),
            VidenoaClientError::ServerStatus { status: 503 },
        ),
        (429, Vec::new(), VidenoaClientError::RateLimited),
        (
            401,
            Vec::new(),
            VidenoaClientError::ClientStatus {
                status: 401,
                reason: None,
                code: None,
            },
        ),
        (
            403,
            format!(r#"{{"error":"{reason}","code":"host_not_allowed"}}"#).into_bytes(),
            VidenoaClientError::ClientStatus {
                status: 403,
                reason: Some(reason.to_owned()),
                code: Some(ErrorCode::HostNotAllowed),
            },
        ),
    ];
    let other: SubmissionKey = "00000000-0000-4000-8000-000000000a03".parse()?;
    for (index, (status, body, expected)) in cases.into_iter().enumerate() {
        server
            .set_fault(Fault::Response(ResponseFault {
                route: Route::JobLookup,
                status,
                body,
            }))
            .await;
        let error = client
            .cancel_submission_key(other)
            .await
            .expect_err("scripted answer must fail");
        assert_eq!(error, expected, "case {index}");
    }

    // And: a Worker that routes only the lookup is asked through it, which
    // answers without recording the key.
    server.route_key_lookup_only();
    let found = client.cancel_submission_key(accepted).await?;
    assert_eq!(found.map(|receipt| receipt.id), Some(job));
    assert!(client.cancel_submission_key(other).await?.is_none());
    assert_eq!(
        client.run(&workflow, other, &params).await?.outcome,
        RunOutcome::Created
    );
    Ok(())
}

#[tokio::test]
async fn a_refused_host_name_is_reported_by_every_job_request() -> TestResult {
    // Given: a Worker whose job routes refuse the Host this Controller uses.
    let server = MockVidenoa::start().await?;
    let client = test_client(
        &server,
        Duration::from_secs(5),
        Duration::from_secs(1),
        JSON_LIMIT,
    )?;
    let params = BTreeMap::new();
    let workflow = WorkflowName::new("eligible-workflow.json");
    let key: SubmissionKey = "00000000-0000-4000-8000-000000000990".parse()?;
    let job = client.run(&workflow, key, &params).await?.receipt.id;
    let reason = "host 'nas.local' is not allowed; add it to the worker's allowed hosts";
    let body = format!(r#"{{"error":"{reason}","code":"host_not_allowed"}}"#).into_bytes();
    let refused = VidenoaClientError::ClientStatus {
        status: 403,
        reason: Some(reason.to_owned()),
        code: Some(ErrorCode::HostNotAllowed),
    };
    for route in [Route::Run, Route::RunValidate, Route::JobCancel] {
        server
            .set_fault(Fault::Response(ResponseFault {
                route,
                status: 403,
                body: body.clone(),
            }))
            .await;
    }

    // When: the Controller submits, validates and cancels.
    let key: SubmissionKey = "00000000-0000-4000-8000-000000000991".parse()?;
    let run = client.run(&workflow, key, &params).await;
    let validation = client.validate_run(&workflow).await;
    let cancel = client.cancel_job(job).await;

    // Then: each says the Worker refused the host, not that the password is
    // wrong, and validation does not call the workflow invalid.
    assert_eq!(run.expect_err("refused run"), refused);
    assert_eq!(validation.expect_err("refused validation"), refused);
    assert_eq!(cancel.expect_err("refused cancel"), refused);
    assert!(refused.is_host_not_allowed() && !refused.is_authentication());
    Ok(())
}

#[tokio::test]
async fn a_refused_host_name_is_reported_by_file_downloads_and_deletes() -> TestResult {
    // Given: a Worker whose file routes refuse the Host this Controller uses.
    let server = MockVidenoa::start().await?;
    let client = test_client(
        &server,
        Duration::from_secs(5),
        Duration::from_secs(1),
        JSON_LIMIT,
    )?;
    let reason = "host 'nas.local' is not allowed; add it to the worker's allowed hosts";
    let body = format!(r#"{{"error":"{reason}","code":"host_not_allowed"}}"#).into_bytes();
    let refused = VidenoaClientError::ClientStatus {
        status: 403,
        reason: Some(reason.to_owned()),
        code: Some(ErrorCode::HostNotAllowed),
    };
    for route in [Route::Download, Route::DeleteFile] {
        server
            .set_fault(Fault::Response(ResponseFault {
                route,
                status: 403,
                body: body.clone(),
            }))
            .await;
    }

    // When: the Controller downloads and deletes a file.
    let path = FileApiPath::parse("task-992/output.mp4")?;
    let download = client.download(&path, &mut TrackedWriter::default()).await;
    let delete = client.delete_file(&path).await;

    // Then: both say the Worker refused the host, not that the password is wrong.
    assert_eq!(download.expect_err("refused download"), refused);
    assert_eq!(delete.expect_err("refused delete"), refused);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn network_request_stall_and_truncation_errors_remain_distinct() -> TestResult {
    // Given: short configured request/stall bounds and one stored multi-chunk file.
    let mut server = MockVidenoa::start().await?;
    let client = test_client(
        &server,
        Duration::from_millis(75),
        Duration::from_millis(40),
        JSON_LIMIT,
    )?;
    let params = BTreeMap::new();
    let key: SubmissionKey = "00000000-0000-4000-8000-000000000810".parse()?;
    let submitted = client
        .run(&WorkflowName::new("eligible-workflow.json"), key, &params)
        .await?;
    let ticket = server.pause(Checkpoint::BeforePollResponse).await;
    let timeout_client = client.clone();
    let job_id = submitted.receipt.id;
    let timed = tokio::spawn(async move { timeout_client.job(job_id).await });
    server.await_checkpoint(&ticket).await?;

    // When/Then: total request timeout fires while headers are held.
    assert_eq!(
        timed
            .await?
            .expect_err("held response must reach the request timeout"),
        VidenoaClientError::Timeout
    );
    server.release(ticket).await?;

    // When/Then: body stall, truncated body, and refused connection classify independently.
    let path = FileApiPath::parse("fault/large.bin")?;
    server
        .store_file(path.as_str(), &[7_u8; CHUNK_BYTES * 3])
        .await?;
    server.set_fault(Fault::StallDownload).await;
    assert_eq!(
        client
            .download(&path, &mut TrackedWriter::default())
            .await
            .expect_err("stalled body must fail"),
        VidenoaClientError::Stall
    );
    server
        .set_fault(Fault::TruncateDownload { delivered_bytes: 9 })
        .await;
    let truncation_client = test_client(
        &server,
        Duration::from_secs(5),
        Duration::from_secs(1),
        JSON_LIMIT,
    )?;
    assert_eq!(
        truncation_client
            .download(&path, &mut TrackedWriter::default())
            .await
            .expect_err("truncated body must fail"),
        VidenoaClientError::MalformedPayload
    );
    server.set_offline(OfflineMode::ConnectionRefused).await?;
    assert_eq!(
        client.health().await.expect_err("offline socket must fail"),
        VidenoaClientError::Network
    );
    Ok(())
}

#[test]
fn remote_paths_and_tls_configuration_are_parse_only_and_platform_independent() -> TestResult {
    // Given: an HTTPS worker URL and a workflow path containing parent components.
    let worker = WorkerApiUrl::parse("https://worker.example/base")?;
    let timeouts = RemoteTimeouts::new(
        Duration::from_secs(1),
        Duration::from_secs(2),
        Duration::from_secs(1),
    )?;
    let limits = PayloadLimits::new(JSON_LIMIT, CHUNK_BYTES)?;

    // When: the rustls-backed client and sibling output path are constructed without I/O.
    let _client = VidenoaClient::new(worker, timeouts, limits)?;
    let output = sibling_output_path(
        &videnoa_controller::domain::RemotePath::new("../../data/workspace/task/input.mkv"),
        "output.mp4",
    )?;

    // Then: the exact remote parent spelling is preserved and unsafe API paths are rejected.
    assert_eq!(output.as_str(), "../../data/workspace/task/output.mp4");
    assert_eq!(
        FileApiPath::parse("../escape").expect_err("parent path must fail"),
        VidenoaClientError::InvalidFilePath
    );
    Ok(())
}

#[test]
fn sibling_output_path_keeps_the_windows_worker_separator() -> TestResult {
    // Given: upload paths as a Windows Worker reports them, relative and on another drive.
    for (uploaded, expected) in [
        (
            r"data\workspace\task\input.mkv",
            r"data\workspace\task\output.mp4",
        ),
        (r"C:\w\task\input.mkv", r"C:\w\task\output.mp4"),
        (
            r"..\data/workspace\input.mkv",
            r"..\data/workspace\output.mp4",
        ),
    ] {
        // When: the Controller derives the sibling output path on any platform.
        let output = sibling_output_path(
            &videnoa_controller::domain::RemotePath::new(uploaded),
            "output.mp4",
        )?;

        // Then: the output stays beside the input, in the Worker's own spelling.
        assert_eq!(output.as_str(), expected, "{uploaded}");
    }
    Ok(())
}

#[test]
fn capability_cache_expiry_invalidation_and_evidence_priority_are_deterministic() -> TestResult {
    // Given: a deterministic clock, one worker, and a cached eligible workflow.
    let clock = ManualClock::default();
    let worker = WorkerApiUrl::parse("http://worker.example")?;
    let workflow = WorkflowName::new("eligible-workflow.json");
    let catalog = videnoa_controller::remote::CompatibilityCatalog::from_entries([(
        workflow.clone(),
        CompatibilityEntry {
            kind: WorkflowKind::Workflow,
            compatibility: Compatibility::Eligible,
        },
    )]);
    let mut cache = CapabilityCache::new(clock.clone(), Duration::from_millis(100));
    cache.insert(&worker, catalog.clone());

    // When/Then: cache hits before exact expiry and expires at the deterministic TTL boundary.
    assert_eq!(
        cache.resolve(&worker, &workflow, CompatibilityEvidence::default()),
        Some(Compatibility::Eligible)
    );
    clock.advance(Duration::from_millis(99));
    assert_eq!(
        cache.resolve(&worker, &workflow, CompatibilityEvidence::default()),
        Some(Compatibility::Eligible)
    );
    clock.advance(Duration::from_millis(1));
    assert_eq!(
        cache.resolve(&worker, &workflow, CompatibilityEvidence::default()),
        None
    );

    // When/Then: live then durable evidence outrank stale cache, and every invalidation clears it.
    cache.insert(&worker, catalog.clone());
    assert_eq!(
        cache.resolve(
            &worker,
            &workflow,
            CompatibilityEvidence {
                durable: Some(Compatibility::Eligible),
                live: Some(Compatibility::Incompatible),
            },
        ),
        Some(Compatibility::Incompatible)
    );
    assert_eq!(
        cache.resolve(
            &worker,
            &workflow,
            CompatibilityEvidence {
                durable: Some(Compatibility::Incompatible),
                live: None,
            },
        ),
        Some(Compatibility::Incompatible)
    );
    for reason in [
        CacheInvalidation::HealthFailure,
        CacheInvalidation::Restart,
        CacheInvalidation::RemoteError,
    ] {
        cache.insert(&worker, catalog.clone());
        cache.invalidate(&worker, reason);
        assert_eq!(
            cache.resolve(&worker, &workflow, CompatibilityEvidence::default()),
            None
        );
    }
    Ok(())
}

struct TrackedReader {
    bytes: Vec<u8>,
    offset: usize,
    calls: Arc<AtomicUsize>,
    max_read: Arc<AtomicUsize>,
}

impl TrackedReader {
    fn new(bytes: Vec<u8>, calls: Arc<AtomicUsize>, max_read: Arc<AtomicUsize>) -> Self {
        Self {
            bytes,
            offset: 0,
            calls,
            max_read,
        }
    }
}

impl AsyncRead for TrackedReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.max_read
            .fetch_max(buffer.remaining(), Ordering::SeqCst);
        let count = buffer
            .remaining()
            .min(self.bytes.len().saturating_sub(self.offset));
        let end = self.offset + count;
        buffer.put_slice(&self.bytes[self.offset..end]);
        self.offset = end;
        Poll::Ready(Ok(()))
    }
}

#[derive(Default)]
struct TrackedWriter {
    bytes: Vec<u8>,
    write_calls: usize,
    max_write: usize,
}

impl AsyncWrite for TrackedWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.write_calls += 1;
        self.max_write = self.max_write.max(bytes.len());
        self.bytes.extend_from_slice(bytes);
        Poll::Ready(Ok(bytes.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        _context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[derive(Clone, Default)]
struct ManualClock {
    millis: Arc<AtomicU64>,
}

impl ManualClock {
    fn advance(&self, duration: Duration) {
        self.millis.fetch_add(
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
            Ordering::SeqCst,
        );
    }
}

impl MonotonicClock for ManualClock {
    fn now(&self) -> Duration {
        Duration::from_millis(self.millis.load(Ordering::SeqCst))
    }
}

#[tokio::test]
async fn run_body_cut_after_acceptance_is_a_network_failure() -> TestResult {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Given: a Worker that accepts the submission, then drops the connection mid-body.
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let address = listener.local_addr()?;
    let worker = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await?;
        let mut request = Vec::new();
        let mut buffer = [0_u8; 4096];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = socket.read(&mut buffer).await?;
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..read]);
        }
        socket
            .write_all(
                b"HTTP/1.1 201 Created\r\ncontent-type: application/json\r\n\
                  content-length: 200\r\n\r\n{\"id\":\"0000",
            )
            .await?;
        socket.flush().await?;
        std::io::Result::Ok(())
    });
    let client = VidenoaClient::new(
        WorkerApiUrl::parse(&format!("http://{address}/"))?,
        RemoteTimeouts::new(
            Duration::from_secs(2),
            Duration::from_secs(5),
            Duration::from_secs(1),
        )?,
        PayloadLimits::new(JSON_LIMIT, CHUNK_BYTES)?,
    )?;

    // When: the Controller submits.
    let error = client
        .run(
            &WorkflowName::new("eligible-workflow.json"),
            SubmissionKey::random(),
            &BTreeMap::new(),
        )
        .await
        .expect_err("a cut body must fail");
    worker.await??;

    // Then: acceptance is unknown, so the failure is worker-level and replayable.
    assert_eq!(error, VidenoaClientError::Network);
    Ok(())
}
