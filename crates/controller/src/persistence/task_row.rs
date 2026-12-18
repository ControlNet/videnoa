use sqlx::sqlite::SqliteRow;
use sqlx::Row;

use crate::domain::{
    FailureInfo, InputExtension, InputPath, OutputExtension, OutputPath, RemoteJobId,
    RetryMetadata, SourceReference, TaskCreateRequest, TaskId, TaskProgress, WorkerId,
    WorkflowName,
};

use super::codec::{
    boolean, corrupt, decode_json, parse_brand, parse_failure_code, parse_failure_stage,
    parse_optional_timestamp, parse_task_source, parse_task_status, parse_timestamp, rust_u32,
    rust_u64,
};
use super::models::{
    InputContentIdentity, InputIdentity, PublicationEvidence, Sha256Digest, TaskLifecycle,
    TaskRecord,
};
use super::PersistenceError;

pub(super) const TASK_COLUMNS: &str = "id, version, status, input_path, output_path, \
    input_extension, output_extension, workflow, priority, source, source_reference, input_size, \
    input_mtime_ms, input_identity, input_content_identity, worker_id, requested_worker_id, progress_json, attempt_count, failure_stage, failure_code, \
    failure_message, failure_retryable, retry_count, next_retry_at_ms, cancel_requested_at_ms, \
    discarded_at_ms, discarded_worker_folder_pending, \
    created_at_ms, updated_at_ms, reserved_at_ms, upload_started_at_ms, staged_at_ms, \
    submission_started_at_ms, processing_started_at_ms, remote_completed_at_ms, \
    download_started_at_ms, verified_at_ms, publishing_started_at_ms, \
    remote_cleanup_started_at_ms, completed_at_ms, expected_output_size, \
    expected_output_sha256, destination_staging_name, (SELECT remote_job_id FROM task_attempts \
    WHERE task_id = tasks.id ORDER BY attempt_no DESC LIMIT 1) AS remote_job_id";

pub(super) fn map_task(row: &SqliteRow) -> Result<TaskRecord, PersistenceError> {
    let failure_stage: Option<String> = row.try_get("failure_stage")?;
    let failure_code: Option<String> = row.try_get("failure_code")?;
    let failure_message: Option<String> = row.try_get("failure_message")?;
    let failure_retryable: Option<i64> = row.try_get("failure_retryable")?;
    let failure = match (
        failure_stage,
        failure_code,
        failure_message,
        failure_retryable,
    ) {
        (None, None, None, None) => None,
        (Some(stage), Some(code), Some(message), Some(retryable)) => Some(FailureInfo {
            failure_stage: parse_failure_stage(&stage)?,
            failure_code: parse_failure_code(&code)?,
            message,
            retryable: boolean("failure_retryable", retryable)?,
        }),
        values => return Err(corrupt("failure", format_args!("{values:?}"))),
    };
    let worker_id = optional_worker_id(row, "worker_id")?;
    let requested_worker_id = optional_worker_id(row, "requested_worker_id")?;
    let remote_job_id = row
        .try_get::<Option<String>, _>("remote_job_id")?
        .map(|value| parse_brand::<RemoteJobId>("remote_job_id", &value))
        .transpose()?;
    let source_reference = row
        .try_get::<Option<String>, _>("source_reference")?
        .map(SourceReference::new);
    let input_identity = row
        .try_get::<Option<Vec<u8>>, _>("input_identity")?
        .map(|bytes| {
            <[u8; 16]>::try_from(bytes)
                .map(InputIdentity::new)
                .map_err(|bytes| corrupt("input_identity", bytes.len()))
        })
        .transpose()?;
    let input_content_identity = row
        .try_get::<Option<Vec<u8>>, _>("input_content_identity")?
        .map(|bytes| {
            <[u8; 16]>::try_from(bytes)
                .map(InputContentIdentity::new)
                .map_err(|bytes| corrupt("input_content_identity", bytes.len()))
        })
        .transpose()?;
    Ok(TaskRecord {
        id: parse_brand::<TaskId>("id", row.try_get("id")?)?,
        version: rust_u64("version", row.try_get("version")?)?,
        status: parse_task_status(row.try_get("status")?)?,
        request: TaskCreateRequest {
            input_path: InputPath::new(row.try_get::<String, _>("input_path")?),
            output_path: OutputPath::new(row.try_get::<String, _>("output_path")?),
            workflow: WorkflowName::new(row.try_get::<String, _>("workflow")?),
            priority: row.try_get("priority")?,
            source: parse_task_source(row.try_get("source")?)?,
            source_reference,
        },
        input_extension: InputExtension::new(row.try_get::<String, _>("input_extension")?),
        output_extension: OutputExtension::new(row.try_get::<String, _>("output_extension")?),
        input_size: rust_u64("input_size", row.try_get("input_size")?)?,
        input_mtime: parse_timestamp("input_mtime_ms", row.try_get("input_mtime_ms")?)?,
        input_identity,
        input_content_identity,
        worker_id,
        requested_worker_id,
        remote_job_id,
        progress: decode_json::<TaskProgress>("progress_json", row.try_get("progress_json")?)?,
        attempt_count: rust_u32("attempt_count", row.try_get("attempt_count")?)?,
        failure,
        retry: RetryMetadata {
            retry_count: rust_u32("retry_count", row.try_get("retry_count")?)?,
            next_retry_at: parse_optional_timestamp(
                "next_retry_at_ms",
                row.try_get("next_retry_at_ms")?,
            )?,
        },
        cancel_requested_at: parse_optional_timestamp(
            "cancel_requested_at_ms",
            row.try_get("cancel_requested_at_ms")?,
        )?,
        discarded_at: optional_time(row, "discarded_at_ms")?,
        discarded_worker_folder_pending: boolean(
            "discarded_worker_folder_pending",
            row.try_get("discarded_worker_folder_pending")?,
        )?,
        created_at: parse_timestamp("created_at_ms", row.try_get("created_at_ms")?)?,
        updated_at: parse_timestamp("updated_at_ms", row.try_get("updated_at_ms")?)?,
        lifecycle: lifecycle(row)?,
        publication: publication(row)?,
    })
}

fn publication(row: &SqliteRow) -> Result<PublicationEvidence, PersistenceError> {
    let sha: Option<Vec<u8>> = row.try_get("expected_output_sha256")?;
    let expected_output_sha256 = sha
        .map(|bytes| {
            <[u8; 32]>::try_from(bytes)
                .map(Sha256Digest::new)
                .map_err(|bytes| corrupt("expected_output_sha256", bytes.len()))
        })
        .transpose()?;
    Ok(PublicationEvidence {
        expected_output_size: row
            .try_get::<Option<i64>, _>("expected_output_size")?
            .map(|value| rust_u64("expected_output_size", value))
            .transpose()?,
        expected_output_sha256,
        destination_staging_name: row.try_get("destination_staging_name")?,
    })
}

fn lifecycle(row: &SqliteRow) -> Result<TaskLifecycle, PersistenceError> {
    Ok(TaskLifecycle {
        reserved_at: optional_time(row, "reserved_at_ms")?,
        upload_started_at: optional_time(row, "upload_started_at_ms")?,
        staged_at: optional_time(row, "staged_at_ms")?,
        submission_started_at: optional_time(row, "submission_started_at_ms")?,
        processing_started_at: optional_time(row, "processing_started_at_ms")?,
        remote_completed_at: optional_time(row, "remote_completed_at_ms")?,
        download_started_at: optional_time(row, "download_started_at_ms")?,
        verified_at: optional_time(row, "verified_at_ms")?,
        publishing_started_at: optional_time(row, "publishing_started_at_ms")?,
        remote_cleanup_started_at: optional_time(row, "remote_cleanup_started_at_ms")?,
        completed_at: optional_time(row, "completed_at_ms")?,
    })
}

fn optional_time(
    row: &SqliteRow,
    field: &'static str,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, PersistenceError> {
    parse_optional_timestamp(field, row.try_get(field)?)
}

fn optional_worker_id(
    row: &SqliteRow,
    column: &'static str,
) -> Result<Option<WorkerId>, PersistenceError> {
    row.try_get::<Option<String>, _>(column)?
        .map(|value| parse_brand::<WorkerId>(column, &value))
        .transpose()
}
