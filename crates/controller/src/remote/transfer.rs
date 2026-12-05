use reqwest::StatusCode;
use tokio::io::{AsyncWrite, AsyncWriteExt};

use super::transport::{classify_response_body, ensure_success, stalled};
use super::{DownloadReceipt, FileApiPath, FileStat, VidenoaClient, VidenoaClientError};

impl VidenoaClient {
    /// Streams one remote file into the provided writer.
    ///
    /// # Errors
    /// Returns [`VidenoaClientError`] for local I/O, transport, status, stall, or truncation.
    pub async fn download<W>(
        &self,
        path: &FileApiPath,
        writer: &mut W,
    ) -> Result<DownloadReceipt, VidenoaClientError>
    where
        W: AsyncWrite + Unpin,
    {
        self.ensure_transport().await?;
        // Bound header wait and each body read separately so an active download
        // can exceed the short control-request deadline.
        let response = stalled(
            self.timeouts.stall,
            self.authenticated(self.http.get(self.endpoint(&file_endpoint(path, None))?))
                .send(),
        )
        .await?
        .map_err(|error| self.transport_failure(classify_download_start(&error)))?;
        if response.status() == StatusCode::FORBIDDEN {
            return Err(self.forbidden(response).await);
        }
        ensure_success(response.status())?;
        self.copy_download(response, writer).await
    }

    /// Fetches typed metadata for one remote workspace path.
    ///
    /// # Errors
    /// Returns [`VidenoaClientError`] for transport, status, bounds, or payload failures.
    pub async fn stat(&self, path: &FileApiPath) -> Result<FileStat, VidenoaClientError> {
        let response = self
            .send_authenticated(
                self.http
                    .get(self.endpoint(&file_endpoint(path, Some("stat")))?),
            )
            .await?;
        self.json(response).await
    }

    /// Deletes one remote workspace file or directory.
    ///
    /// # Errors
    /// Returns [`VidenoaClientError`] for transport or typed status failures.
    pub async fn delete_file(&self, path: &FileApiPath) -> Result<(), VidenoaClientError> {
        let response = self
            .send_authenticated(self.http.delete(self.endpoint(&file_endpoint(path, None))?))
            .await?;
        if response.status() == StatusCode::FORBIDDEN {
            return Err(self.forbidden(response).await);
        }
        ensure_success(response.status())
    }

    async fn copy_download<W>(
        &self,
        mut response: reqwest::Response,
        writer: &mut W,
    ) -> Result<DownloadReceipt, VidenoaClientError>
    where
        W: AsyncWrite + Unpin,
    {
        let expected = response
            .content_length()
            .ok_or(VidenoaClientError::MalformedPayload)?;
        let mut bytes = 0_u64;
        loop {
            let chunk = stalled(self.timeouts.stall, response.chunk())
                .await?
                .map_err(|error| classify_response_body(&error))?;
            let Some(chunk) = chunk else {
                break;
            };
            for part in chunk.chunks(self.limits.transfer_chunk_bytes) {
                writer
                    .write_all(part)
                    .await
                    .map_err(|_| VidenoaClientError::LocalIo)?;
            }
            bytes = bytes
                .checked_add(
                    u64::try_from(chunk.len()).map_err(|_| VidenoaClientError::MalformedPayload)?,
                )
                .ok_or(VidenoaClientError::MalformedPayload)?;
        }
        if expected != bytes {
            return Err(VidenoaClientError::MalformedPayload);
        }
        Ok(DownloadReceipt { bytes })
    }
}

fn classify_download_start(error: &reqwest::Error) -> VidenoaClientError {
    if error.is_timeout() {
        VidenoaClientError::Timeout
    } else if error.is_connect() {
        VidenoaClientError::Network
    } else {
        VidenoaClientError::MalformedPayload
    }
}

pub(super) fn file_endpoint<'a>(path: &'a FileApiPath, suffix: Option<&'a str>) -> Vec<&'a str> {
    let mut segments = vec!["api", "files"];
    segments.extend(path.segments());
    if let Some(suffix) = suffix {
        segments.push(suffix);
    }
    segments
}
