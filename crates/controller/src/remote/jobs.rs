use std::collections::BTreeMap;

use reqwest::StatusCode;
use serde_json::Value;

use crate::domain::{RemoteJobId, SubmissionKey, WorkflowName};

use videnoa_protocol::{ErrorCode, RunWorkflowRequest};

use super::transport::{ensure_success, forbidden, Rejection};
use super::{
    Job, RunOutcome, RunReceipt, RunSubmission, RunValidation, VidenoaClient, VidenoaClientError,
};

impl VidenoaClient {
    /// Submits a saved workflow with a durable idempotency key.
    ///
    /// # Errors
    /// Returns [`VidenoaClientError`] for transport, status, bounds, or payload failures.
    pub async fn run(
        &self,
        workflow: &WorkflowName,
        key: SubmissionKey,
        params: &BTreeMap<String, Value>,
    ) -> Result<RunSubmission, VidenoaClientError> {
        let response = self
            .send_authenticated(
                self.http
                    .post(self.endpoint(&["api", "run"])?)
                    .header("idempotency-key", key.to_string())
                    .json(&RunWorkflowRequest {
                        workflow_name: Some(workflow.run_name().to_owned()),
                        params: Some(params.clone()),
                    }),
            )
            .await?;
        let outcome = match response.status() {
            StatusCode::CREATED => RunOutcome::Created,
            StatusCode::OK => RunOutcome::Replayed,
            status if status.is_client_error() || status.is_server_error() => {
                let rejection = self.rejection(response).await;
                return Err(run_rejection(status, rejection));
            }
            status => {
                ensure_success(status)?;
                return Err(VidenoaClientError::MalformedPayload);
            }
        };
        // The Worker accepted the request, so a body that breaks off leaves
        // acceptance unknown: report it like a dropped connection, so the
        // caller replays the same key instead of failing the task. A body
        // that arrives whole but does not decode stays malformed.
        let body = self
            .bounded_body(response)
            .await
            .map_err(|error| match error {
                VidenoaClientError::MalformedPayload => VidenoaClientError::Network,
                error => error,
            })?;
        let receipt: RunReceipt =
            serde_json::from_slice(&body).map_err(|_| VidenoaClientError::MalformedPayload)?;
        Ok(RunSubmission { outcome, receipt })
    }

    /// Asks the Worker whether `run` would accept this workflow, without
    /// creating a job.
    ///
    /// # Errors
    /// Returns [`VidenoaClientError`] for transport or unexpected status failures.
    pub async fn validate_run(
        &self,
        workflow: &WorkflowName,
    ) -> Result<RunValidation, VidenoaClientError> {
        let response = self
            .send_authenticated(
                self.http
                    .post(self.endpoint(&["api", "run", "validate"])?)
                    .json(&RunWorkflowRequest {
                        workflow_name: Some(workflow.run_name().to_owned()),
                        params: None,
                    }),
            )
            .await?;
        let status = response.status();
        if status == StatusCode::NO_CONTENT {
            return Ok(RunValidation::Valid);
        }
        if !(status.is_client_error() || status.is_server_error()) {
            ensure_success(status)?;
            return Err(VidenoaClientError::UnexpectedStatus {
                status: status.as_u16(),
            });
        }
        let rejection = self.rejection(response).await;
        match run_rejection(status, rejection) {
            // A refused Host is about the Worker, not this workflow.
            error if error.is_host_not_allowed() => Err(error),
            VidenoaClientError::ClientStatus {
                status: 400 | 422,
                reason,
                ..
            }
            | VidenoaClientError::ClientStatus {
                reason,
                code: Some(_),
                ..
            } => Ok(RunValidation::Invalid {
                reason: reason.unwrap_or_else(|| "the worker rejected this workflow".to_owned()),
            }),
            // Workers that predate the route answer a bare 404.
            VidenoaClientError::NotFound => Ok(RunValidation::Unknown),
            error => Err(error),
        }
    }

    /// Finds the job a run with `key` created, without creating one. Only
    /// protocol-2 Workers serve this.
    ///
    /// # Errors
    /// Returns [`VidenoaClientError::NotFound`] when the Worker created no job
    /// with the key, and other [`VidenoaClientError`]s for transport, status,
    /// bounds, or payload failures. A 404 without the Worker's `job_not_found`
    /// code is no evidence about the key and reads as an unexpected status.
    pub async fn job_by_submission_key(
        &self,
        key: SubmissionKey,
    ) -> Result<RunReceipt, VidenoaClientError> {
        let key = key.to_string();
        let response = self
            .send_authenticated(self.http.get(self.endpoint(&[
                "api",
                "jobs",
                "by-idempotency-key",
                &key,
            ])?))
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            let rejection = self.rejection(response).await;
            return Err(if rejection.code == Some(ErrorCode::JobNotFound) {
                VidenoaClientError::NotFound
            } else {
                VidenoaClientError::UnexpectedStatus {
                    status: StatusCode::NOT_FOUND.as_u16(),
                }
            });
        }
        self.json(response).await
    }

    /// Cancels the submission with `key` before it creates a job: answers the
    /// job a run with `key` already created, or `None` once the Worker has
    /// recorded that a run with `key` must create none, so a run still in
    /// flight from a crashed Controller cannot start one. Only protocol-2
    /// Workers serve this. Those up to v0.1.12 route only the lookup and
    /// answer 405, and are asked by [`Self::job_by_submission_key`] instead,
    /// which leaves no record.
    ///
    /// # Errors
    /// Returns [`VidenoaClientError`] for transport, status, bounds, or payload
    /// failures. No 404 is evidence about the key, so every 404 reads as an
    /// unexpected status.
    pub async fn cancel_submission_key(
        &self,
        key: SubmissionKey,
    ) -> Result<Option<RunReceipt>, VidenoaClientError> {
        let key_text = key.to_string();
        let response = self
            .send_authenticated(self.http.delete(self.endpoint(&[
                "api",
                "jobs",
                "by-idempotency-key",
                &key_text,
            ])?))
            .await?;
        match response.status() {
            StatusCode::OK => self.json(response).await.map(Some),
            StatusCode::NO_CONTENT => Ok(None),
            StatusCode::METHOD_NOT_ALLOWED => match self.job_by_submission_key(key).await {
                Ok(receipt) => Ok(Some(receipt)),
                Err(VidenoaClientError::NotFound) => Ok(None),
                Err(error) => Err(error),
            },
            StatusCode::FORBIDDEN => Err(self.forbidden(response).await),
            status @ StatusCode::NOT_FOUND => Err(VidenoaClientError::UnexpectedStatus {
                status: status.as_u16(),
            }),
            status => {
                ensure_success(status)?;
                Err(VidenoaClientError::UnexpectedStatus {
                    status: status.as_u16(),
                })
            }
        }
    }

    /// Polls one remote job by typed identifier.
    ///
    /// # Errors
    /// Returns [`VidenoaClientError`] for transport, status, bounds, or payload failures.
    pub async fn job(&self, id: RemoteJobId) -> Result<Job, VidenoaClientError> {
        let id = id.to_string();
        let response = self
            .send_authenticated(self.http.get(self.endpoint(&["api", "jobs", &id])?))
            .await?;
        self.json(response).await
    }

    /// Cancels and removes one remote job.
    ///
    /// # Errors
    /// Returns [`VidenoaClientError`] for transport or typed status failures.
    pub async fn cancel_job(&self, id: RemoteJobId) -> Result<(), VidenoaClientError> {
        let id = id.to_string();
        let response = self
            .send_authenticated(self.http.delete(self.endpoint(&["api", "jobs", &id])?))
            .await?;
        if response.status() == StatusCode::FORBIDDEN {
            return Err(self.forbidden(response).await);
        }
        ensure_success(response.status())
    }
}

/// Why a submission failed, when a Worker answers 422 to the run request
/// itself rather than to the workflow.
const INCOMPATIBLE_RUN_REQUEST: &str =
    "the worker cannot read this Controller's run request; update the worker";

/// Reads a rejected run by its code first, since the code says whether a
/// retry can help whatever the status. Without a known code the status
/// decides, as it does for protocol-1 Workers.
fn run_rejection(status: StatusCode, rejection: Rejection) -> VidenoaClientError {
    let Rejection { reason, code } = rejection;
    match code {
        Some(ErrorCode::QueueFull | ErrorCode::ShuttingDown) => VidenoaClientError::ServerStatus {
            status: status.as_u16(),
        },
        // A Controller cancelled this key before any job existed for it.
        Some(ErrorCode::IdempotencyConflict | ErrorCode::SubmissionCancelled) => {
            VidenoaClientError::Conflict
        }
        Some(
            code @ (ErrorCode::InvalidIdempotencyKey
            | ErrorCode::WorkflowNameInvalid
            | ErrorCode::WorkflowNotFound
            | ErrorCode::WorkflowUnreadable
            | ErrorCode::WorkflowInvalid
            | ErrorCode::JobStoreUnavailable),
        ) => VidenoaClientError::ClientStatus {
            status: status.as_u16(),
            reason,
            code: Some(code),
        },
        _ => match status {
            StatusCode::FORBIDDEN => forbidden(Rejection { reason, code }),
            // The Worker validates the workflow on submission; keep its
            // reason so the task failure says what to fix.
            StatusCode::BAD_REQUEST => VidenoaClientError::ClientStatus {
                status: status.as_u16(),
                reason,
                code,
            },
            StatusCode::UNPROCESSABLE_ENTITY => VidenoaClientError::ClientStatus {
                status: status.as_u16(),
                reason: Some(INCOMPATIBLE_RUN_REQUEST.to_owned()),
                code: None,
            },
            status => match ensure_success(status) {
                Err(error) => error,
                Ok(()) => VidenoaClientError::UnexpectedStatus {
                    status: status.as_u16(),
                },
            },
        },
    }
}
