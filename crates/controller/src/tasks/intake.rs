use std::path::Path;

use chrono::{DateTime, Utc};

use crate::domain::{
    FieldErrorCode, IdempotencyKey, InputExtension, OutputExtension, SseEvent, SseEventId, Task,
    TaskCreateRequest, TaskId,
};
use crate::operations::EventHub;
use crate::paths::{PathCapabilities, PathError};
use crate::persistence::{IdempotencyRecord, InputIdentity, NewTask, Store, TaskIngressOutcome};

use super::error::TaskApiError;
use super::{fingerprint, mapping};

const PRIORITY_MIN: i32 = -100;
const PRIORITY_MAX: i32 = 100;
const WORKFLOW_MAX_BYTES: usize = 128;
const SOURCE_REFERENCE_MAX_BYTES: usize = 512;

#[derive(Clone)]
pub struct TaskService {
    store: Store,
    pub(super) paths: PathCapabilities,
    pub(super) events: EventHub,
}

pub(crate) enum IntakeOutcome {
    Created(Task),
    Replayed(Task),
}

impl TaskService {
    #[must_use]
    pub fn new(store: Store, paths: PathCapabilities) -> Self {
        Self {
            store,
            paths,
            events: EventHub::new(),
        }
    }

    #[must_use]
    pub fn with_events(store: Store, paths: PathCapabilities, events: EventHub) -> Self {
        Self {
            store,
            paths,
            events,
        }
    }

    #[must_use]
    pub fn with_event_hub(mut self, events: EventHub) -> Self {
        self.events = events;
        self
    }

    pub(crate) fn store(&self) -> &Store {
        &self.store
    }

    pub(crate) async fn suggest_paths(
        &self,
        prefix: String,
        directories_only: bool,
    ) -> Result<crate::paths::PathSuggestions, TaskApiError> {
        let paths = self.paths.clone();
        tokio::task::spawn_blocking(move || paths.suggest_paths(&prefix, directories_only))
            .await
            .map_err(|_| TaskApiError::Internal)?
            .map_err(|error| path_error("prefix", &error))
    }

    pub(crate) async fn create(
        &self,
        key: IdempotencyKey,
        request: TaskCreateRequest,
    ) -> Result<IntakeOutcome, TaskApiError> {
        let request_fingerprint =
            fingerprint::fingerprint(&request).map_err(|_| TaskApiError::Internal)?;
        if let Some(outcome) = self.preflight(&key, request_fingerprint).await? {
            return Ok(outcome);
        }
        self.ensure_runnable_workflow(&request.workflow).await?;
        let service = self.clone();
        let task = tokio::task::spawn_blocking(move || service.prepare_task(request))
            .await
            .map_err(|_| TaskApiError::Internal)??;
        let task_id = task.id;
        let now = task.created_at;
        let record = IdempotencyRecord {
            key,
            request_fingerprint,
            task_id,
            created_at: now,
        };
        // History retention deletes a finished task together with its key, so
        // a replayed task that is gone by the time it is loaded was purged in
        // between: the key is free again, and the request is admitted once more.
        for _ in 0..2 {
            match self
                .store
                .insert_task_with_idempotency(&task, &record)
                .await
                .map_err(|_| TaskApiError::Internal)?
            {
                TaskIngressOutcome::Inserted => {
                    let task = self.load(task_id).await?;
                    self.events.publish(SseEvent::TaskUpdated {
                        event_id: SseEventId::random(),
                        task: task.clone(),
                    });
                    return Ok(IntakeOutcome::Created(task));
                }
                TaskIngressOutcome::Replay(existing) => {
                    if let Some(task) = self.find(existing).await? {
                        return Ok(IntakeOutcome::Replayed(task));
                    }
                }
                TaskIngressOutcome::Conflict => return Err(TaskApiError::Conflict),
            }
        }
        Err(TaskApiError::Internal)
    }

    pub(super) fn prepare_task(&self, request: TaskCreateRequest) -> Result<NewTask, TaskApiError> {
        validate_request(&request)?;
        let input_extension = extension(request.input_path.as_str(), "input_path")?;
        let output_extension = extension(request.output_path.as_str(), "output_path")?;
        let input = self
            .paths
            .open_input(request.input_path.as_str())
            .map_err(|error| path_error("input_path", &error))?;
        let output = self
            .paths
            .open_output(request.output_path.as_str())
            .map_err(|error| path_error("output_path", &error))?;
        input
            .revalidate_metadata()
            .map_err(|error| path_error("input_path", &error))?;
        output
            .revalidate_missing()
            .map_err(|error| path_error("output_path", &error))?;
        let now = Utc::now();
        let task_id = TaskId::random();
        let request = TaskCreateRequest {
            input_path: crate::domain::InputPath::new(
                input
                    .display_path()
                    .to_str()
                    .ok_or(TaskApiError::Internal)?,
            ),
            output_path: crate::domain::OutputPath::new(
                output
                    .display_path()
                    .to_str()
                    .ok_or(TaskApiError::Internal)?,
            ),
            ..request
        };
        Ok(NewTask {
            id: task_id,
            request,
            input_extension: InputExtension::new(input_extension),
            output_extension: OutputExtension::new(output_extension),
            input_size: input.snapshot().length,
            input_mtime: DateTime::<Utc>::from(input.snapshot().modified),
            input_identity: InputIdentity::new(input.snapshot().platform_identity()),
            input_content_identity: crate::persistence::InputContentIdentity::new(
                input.snapshot().content_identity(),
            ),
            created_at: now,
        })
    }

    async fn preflight(
        &self,
        key: &IdempotencyKey,
        request_fingerprint: [u8; 32],
    ) -> Result<Option<IntakeOutcome>, TaskApiError> {
        let Some(record) = self
            .store
            .task_idempotency(key)
            .await
            .map_err(|_| TaskApiError::Internal)?
        else {
            return Ok(None);
        };
        if record.request_fingerprint != request_fingerprint {
            return Err(TaskApiError::Conflict);
        }
        // A task purged since its key was read took the key with it.
        Ok(self
            .find(record.task_id)
            .await?
            .map(IntakeOutcome::Replayed))
    }

    async fn load(&self, id: TaskId) -> Result<Task, TaskApiError> {
        self.find(id).await?.ok_or(TaskApiError::Internal)
    }

    async fn find(&self, id: TaskId) -> Result<Option<Task>, TaskApiError> {
        Ok(self
            .store
            .task(id)
            .await
            .map_err(|_| TaskApiError::Internal)?
            .map(mapping::task))
    }
}

pub(super) fn validate_workflow_priority(
    workflow: &str,
    priority: i32,
) -> Result<(), TaskApiError> {
    if !(PRIORITY_MIN..=PRIORITY_MAX).contains(&priority) {
        return Err(TaskApiError::invalid(
            "priority",
            FieldErrorCode::OutOfRange,
            "priority must be between -100 and 100",
        ));
    }
    bounded_string(workflow, "workflow", WORKFLOW_MAX_BYTES)
}

fn validate_request(request: &TaskCreateRequest) -> Result<(), TaskApiError> {
    validate_workflow_priority(request.workflow.as_str(), request.priority)?;
    validate_source_reference(request.source_reference.as_ref())
}

pub(super) fn validate_source_reference(
    reference: Option<&crate::domain::SourceReference>,
) -> Result<(), TaskApiError> {
    if let Some(reference) = reference {
        bounded_string(
            reference.as_str(),
            "source_reference",
            SOURCE_REFERENCE_MAX_BYTES,
        )?;
    }
    Ok(())
}

fn bounded_string(value: &str, field: &'static str, maximum: usize) -> Result<(), TaskApiError> {
    if value.is_empty() {
        return Err(TaskApiError::invalid(
            field,
            FieldErrorCode::Required,
            "value must not be empty",
        ));
    }
    if value.len() > maximum {
        return Err(TaskApiError::invalid(
            field,
            FieldErrorCode::OutOfRange,
            "value is too long",
        ));
    }
    Ok(())
}

fn extension(path: &str, field: &'static str) -> Result<String, TaskApiError> {
    Path::new(path)
        .extension()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            TaskApiError::invalid(
                field,
                FieldErrorCode::InvalidValue,
                "final filename must have an extension",
            )
        })
}

fn path_error(field: &'static str, error: &PathError) -> TaskApiError {
    let message = match error {
        PathError::OutputExists { .. } => "output must not already exist",
        PathError::InputNotRegular { .. } => "input must be an existing regular file",
        PathError::InputChanged { .. } => "input changed during task intake",
        PathError::CrossFilesystemPublication { .. } => {
            "safe atomic publication is unavailable across these filesystems or mounts"
        }
        PathError::OutsideRoots { .. }
        | PathError::InvalidPath { .. }
        | PathError::SymlinkComponent { .. }
        | PathError::RootChanged { .. }
        | PathError::OutputParentChanged { .. }
        | PathError::Io { .. } => {
            "path is unsafe, private, or unavailable to the Controller process"
        }
    };
    TaskApiError::invalid(field, FieldErrorCode::InvalidValue, message)
}
