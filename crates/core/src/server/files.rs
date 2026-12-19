use std::io::ErrorKind;
use std::path::{Path as StdPath, PathBuf};

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::TryStreamExt;
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio_util::io::{ReaderStream, StreamReader};
use videnoa_protocol::{FileStatResponse, UploadResponse};

use super::{AppError, AppState};

pub(crate) mod path;

use path::{resolve_workspace_path, PathRequirement};

pub(super) async fn upload_file(
    State(state): State<AppState>,
    Path(relative_path): Path<String>,
    request: Request,
) -> Result<Json<UploadResponse>, AppError> {
    let workspace_root = &state.inner.workspace_root;
    let resolved = resolve_workspace_path(
        workspace_root,
        &relative_path,
        PathRequirement::AllowMissing,
    )
    .await?;
    // `GET <dir>/stat` returns the metadata of `<dir>`, so a file stored
    // there could be uploaded but never downloaded.
    if resolved.relative.ends_with("/stat") {
        return Err(AppError::BadRequest(format!(
            "file name `stat` is reserved below a directory because `GET .../stat` reads metadata: {}",
            resolved.relative
        )));
    }
    let parent = resolved.absolute.parent().ok_or_else(|| {
        AppError::BadRequest("file path must have a parent directory".to_string())
    })?;

    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|error| io_error("create upload parent", parent, error))?;

    let resolved = resolve_workspace_path(
        workspace_root,
        &relative_path,
        PathRequirement::AllowMissing,
    )
    .await?;
    let parent = resolved.absolute.parent().ok_or_else(|| {
        AppError::BadRequest("file path must have a parent directory".to_string())
    })?;
    match tokio::fs::symlink_metadata(&resolved.absolute).await {
        Ok(metadata) if metadata.is_dir() => {
            return Err(AppError::BadRequest(format!(
                "upload path is a directory: {}",
                resolved.relative
            )));
        }
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => {
            return Err(io_error("inspect upload target", &resolved.absolute, error));
        }
    }

    // Stream into a hidden file beside the target and move it into place only
    // once the whole body has arrived, so a broken upload leaves any earlier
    // file intact. The staging file is removed if anything fails.
    let mut builder = tempfile::Builder::new();
    builder.prefix(".videnoa-upload.").suffix(".videnoa-upload");
    // Give the upload the umask-based mode of any new file rather than a temp
    // file's owner-only one.
    #[cfg(unix)]
    builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o666));
    let staged = builder
        .tempfile_in(parent)
        .map_err(|error| io_error("create upload staging file", parent, error))?;
    let (file, staged) = staged.into_parts();

    let stream = request
        .into_body()
        .into_data_stream()
        .map_err(std::io::Error::other);
    let mut reader = StreamReader::new(stream);
    let mut writer = BufWriter::new(tokio::fs::File::from_std(file));
    let size = tokio::io::copy(&mut reader, &mut writer)
        .await
        .map_err(|error| io_error("stream upload", &resolved.absolute, error))?;
    writer
        .flush()
        .await
        .map_err(|error| io_error("flush upload", &resolved.absolute, error))?;
    writer
        .into_inner()
        .sync_all()
        .await
        .map_err(|error| io_error("sync upload", &resolved.absolute, error))?;

    staged
        .persist(&resolved.absolute)
        .map_err(|error| io_error("move upload into place", &resolved.absolute, error.error))?;

    Ok(Json(UploadResponse {
        path: workflow_response_path(&resolved.absolute)?,
        size,
    }))
}

pub(super) async fn get_file_or_stat(
    State(state): State<AppState>,
    Path(relative_path): Path<String>,
) -> Result<Response, AppError> {
    let workspace_root = &state.inner.workspace_root;

    if let Some(stat_path) = relative_path.strip_suffix("/stat") {
        let resolved =
            resolve_workspace_path(workspace_root, stat_path, PathRequirement::Existing).await?;
        let metadata = tokio::fs::metadata(&resolved.absolute)
            .await
            .map_err(|error| io_error("read file metadata", &resolved.absolute, error))?;

        return Ok(Json(FileStatResponse {
            path: workflow_response_path(&resolved.absolute)?,
            size: metadata.len(),
            is_file: metadata.is_file(),
            is_dir: metadata.is_dir(),
        })
        .into_response());
    }

    let resolved =
        resolve_workspace_path(workspace_root, &relative_path, PathRequirement::Existing).await?;
    // Check the type before opening: opening a FIFO blocks until a writer
    // appears, and opening a directory fails on Windows.
    let metadata = tokio::fs::metadata(&resolved.absolute)
        .await
        .map_err(|error| io_error("read download metadata", &resolved.absolute, error))?;
    if !metadata.is_file() {
        return Err(AppError::BadRequest(format!(
            "download path is not a file: {}",
            resolved.relative
        )));
    }
    // Take the length from the opened handle, so a file replaced after the
    // check is not served with a stale length.
    let file = tokio::fs::File::open(&resolved.absolute)
        .await
        .map_err(|error| io_error("open download", &resolved.absolute, error))?;
    let metadata = file
        .metadata()
        .await
        .map_err(|error| io_error("read download metadata", &resolved.absolute, error))?;
    if !metadata.is_file() {
        return Err(AppError::BadRequest(format!(
            "download path is not a file: {}",
            resolved.relative
        )));
    }

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, metadata.len().to_string())
        .body(Body::from_stream(ReaderStream::new(file)))
        .map_err(|error| AppError::Internal(format!("failed to build download response: {error}")))
}

pub(super) async fn delete_file(
    State(state): State<AppState>,
    Path(relative_path): Path<String>,
) -> Result<StatusCode, AppError> {
    let resolved = resolve_workspace_path(
        &state.inner.workspace_root,
        &relative_path,
        PathRequirement::Existing,
    )
    .await?;
    let metadata = tokio::fs::symlink_metadata(&resolved.absolute)
        .await
        .map_err(|error| io_error("inspect delete target", &resolved.absolute, error))?;

    if metadata.is_dir() {
        tokio::fs::remove_dir_all(&resolved.absolute)
            .await
            .map_err(|error| io_error("delete directory", &resolved.absolute, error))?;
    } else if metadata.is_file() {
        tokio::fs::remove_file(&resolved.absolute)
            .await
            .map_err(|error| io_error("delete file", &resolved.absolute, error))?;
    } else {
        return Err(AppError::BadRequest(format!(
            "unsupported file type: {}",
            resolved.relative
        )));
    }

    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn reject_workspace_root_delete(
    State(state): State<AppState>,
) -> Result<StatusCode, AppError> {
    let _ =
        resolve_workspace_path(&state.inner.workspace_root, "", PathRequirement::Existing).await?;
    Err(AppError::BadRequest(
        "workspace root cannot be deleted".to_string(),
    ))
}

fn io_error(action: &str, path: &std::path::Path, error: std::io::Error) -> AppError {
    if error.kind() == ErrorKind::NotFound {
        AppError::NotFound(format!("path not found: {}", path.display()))
    } else {
        AppError::Internal(format!("failed to {action} {}: {error}", path.display()))
    }
}

/// Paths are made relative to `base` when they share its root. A path on
/// another Windows drive has no relative form, so it stays absolute.
fn relative_to_or_absolute(path: &StdPath, base: &StdPath) -> PathBuf {
    if path.components().next() != base.components().next() {
        return path.to_path_buf();
    }
    pathdiff::diff_paths(path, base).unwrap_or_else(|| path.to_path_buf())
}

fn workflow_response_path(path: &StdPath) -> Result<String, AppError> {
    let current_dir = std::env::current_dir().map_err(|error| {
        AppError::Internal(format!(
            "failed to read process current directory for file metadata: {error}"
        ))
    })?;
    // Canonical paths carry the Windows `\\?\` prefix while the current directory
    // does not; mismatched prefixes would make the diff absolute.
    let (plain_path, plain_current_dir) =
        (dunce::simplified(path), dunce::simplified(&current_dir));
    let relative = relative_to_or_absolute(plain_path, plain_current_dir);

    relative.to_str().map(str::to_owned).ok_or_else(|| {
        AppError::Internal(format!(
            "workflow path is not valid UTF-8: {}",
            relative.display()
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::relative_to_or_absolute;
    use std::path::Path as StdPath;

    #[test]
    fn same_root_paths_become_relative() {
        let root = StdPath::new(if cfg!(windows) { r"C:\" } else { "/" });
        let base = root.join("work").join("app");
        let path = root.join("data").join("clip.mkv");

        assert_eq!(
            relative_to_or_absolute(&path, &base),
            StdPath::new("..").join("..").join("data").join("clip.mkv")
        );
    }

    #[cfg(windows)]
    #[test]
    fn paths_on_another_drive_stay_absolute() {
        let path = StdPath::new(r"C:\Users\runner\Temp\workspace\clip.mkv");

        assert_eq!(
            relative_to_or_absolute(path, StdPath::new(r"D:\a\videnoa")),
            path
        );
    }
}
