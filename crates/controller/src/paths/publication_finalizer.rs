use std::io;
use std::path::{Path, PathBuf};

use cap_std::fs::Dir;

use super::PathError;

pub(crate) struct PublicationFinalizer {
    source_directory: Dir,
    source: PathBuf,
    display_source_parent: PathBuf,
    destination_directory: Dir,
    destination: PathBuf,
    display_destination_parent: PathBuf,
}

impl PublicationFinalizer {
    pub(super) fn new(
        source_directory: Dir,
        source: PathBuf,
        display_source_parent: PathBuf,
        destination_directory: Dir,
        destination: PathBuf,
        display_destination_parent: PathBuf,
    ) -> Self {
        Self {
            source_directory,
            source,
            display_source_parent,
            destination_directory,
            destination,
            display_destination_parent,
        }
    }

    pub(crate) fn rename_noreplace(&self) -> Result<(), PathError> {
        rename_relative(
            &self.source_directory,
            &self.source,
            &self.display_source_parent,
            &self.destination_directory,
            &self.destination,
            &self.display_destination_parent,
        )
    }

    pub(crate) fn sync_parents(&self) -> Result<(), PathError> {
        sync_directory(&self.destination_directory)
            .map_err(|source| io_error(&self.display_destination_parent, source))?;
        sync_directory(&self.source_directory)
            .map_err(|source| io_error(&self.display_source_parent, source))
    }
}

#[cfg(target_os = "linux")]
fn rename_relative(
    source_directory: &Dir,
    source: &Path,
    display_source_parent: &Path,
    destination_directory: &Dir,
    destination: &Path,
    display_destination_parent: &Path,
) -> Result<(), PathError> {
    rustix::fs::renameat_with(
        source_directory,
        source,
        destination_directory,
        destination,
        rustix::fs::RenameFlags::NOREPLACE,
    )
    .map_err(|error| {
        if error == rustix::io::Errno::XDEV {
            PathError::CrossFilesystemPublication {
                source_path: display_source_parent.join(source),
                destination: display_destination_parent.join(destination),
            }
        } else {
            io_error(display_destination_parent, std::io::Error::from(error))
        }
    })
}

#[cfg(windows)]
fn rename_relative(
    _source_directory: &Dir,
    source: &Path,
    display_source_parent: &Path,
    _destination_directory: &Dir,
    destination: &Path,
    display_destination_parent: &Path,
) -> Result<(), PathError> {
    const ERROR_NOT_SAME_DEVICE: i32 = 17;
    let source_path = display_source_parent.join(source);
    let destination_path = display_destination_parent.join(destination);
    renamore::rename_exclusive(
        windows_verbatim_path(&source_path),
        windows_verbatim_path(&destination_path),
    )
    .map_err(|error| {
        if error.raw_os_error() == Some(ERROR_NOT_SAME_DEVICE) {
            PathError::CrossFilesystemPublication {
                source_path,
                destination: destination_path,
            }
        } else {
            io_error(display_destination_parent, error)
        }
    })
}

#[cfg(not(any(target_os = "linux", windows)))]
fn rename_relative(
    _source_directory: &Dir,
    _source: &Path,
    _display_source_parent: &Path,
    _destination_directory: &Dir,
    _destination: &Path,
    display_destination_parent: &Path,
) -> Result<(), PathError> {
    Err(io_error(
        display_destination_parent,
        io::Error::new(
            io::ErrorKind::Unsupported,
            "atomic no-replace publication is unsupported on this platform",
        ),
    ))
}

#[cfg(unix)]
pub(super) fn sync_directory(directory: &Dir) -> Result<(), io::Error> {
    let sync_handle = rustix::fs::openat(
        directory,
        ".",
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .map_err(io::Error::from)?;
    rustix::fs::fsync(sync_handle).map_err(io::Error::from)
}

// Windows cannot flush a directory: `FlushFileBuffers` needs write access, which
// directory handles do not have. Every artifact and evidence file completes its own
// `sync_all` before the same-volume rename, so this is a successful no-op.
#[cfg(windows)]
pub(super) fn sync_directory(_directory: &Dir) -> Result<(), io::Error> {
    Ok(())
}

#[cfg(not(any(unix, windows)))]
pub(super) fn sync_directory(_directory: &Dir) -> Result<(), io::Error> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "durable directory synchronization is unsupported on this platform",
    ))
}

fn io_error(path: &Path, source: io::Error) -> PathError {
    PathError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// Converts an absolute Windows path to verbatim (`\\?\` or `\\?\UNC\`) form so
/// `MoveFileExW` succeeds past `MAX_PATH` (260 characters). Verbatim paths skip
/// Win32 normalization, so `/` separators are converted to `\` and empty or `.`
/// segments are cleaned; paths containing `..`, device namespace paths (`\\.\`),
/// and non-absolute paths are returned unchanged.
#[cfg(any(windows, test))]
fn windows_verbatim_path(path: &Path) -> PathBuf {
    path.to_str().map_or_else(
        || path.to_path_buf(),
        |raw| PathBuf::from(windows_verbatim_spelling(raw)),
    )
}

#[cfg(any(windows, test))]
fn windows_verbatim_spelling(raw: &str) -> String {
    if raw.starts_with(r"\\.\") || raw.starts_with("//./") {
        return raw.to_owned();
    }
    if let Some(rest) = raw
        .strip_prefix(r"\\?\")
        .or_else(|| raw.strip_prefix("//?/"))
    {
        return normalize_verbatim_body(rest).unwrap_or_else(|| raw.to_owned());
    }
    if let Some(rest) = raw.strip_prefix(r"\\").or_else(|| raw.strip_prefix("//")) {
        return format_unc_verbatim(rest).unwrap_or_else(|| raw.to_owned());
    }
    format_drive_verbatim(raw).unwrap_or_else(|| raw.to_owned())
}

#[cfg(any(windows, test))]
fn normalize_verbatim_body(rest: &str) -> Option<String> {
    if rest.len() >= 4
        && rest.as_bytes()[..3].eq_ignore_ascii_case(b"unc")
        && matches!(rest.as_bytes()[3], b'\\' | b'/')
    {
        return format_unc_verbatim(&rest[4..]);
    }
    if let Some(drive_path) = format_drive_verbatim(rest) {
        return Some(drive_path);
    }
    let segments = clean_segments(rest)?;
    let [first, ..] = segments.as_slice() else {
        return None;
    };
    if rest.ends_with(['\\', '/']) && segments.len() == 1 {
        Some(format!(r"\\?\{first}\"))
    } else {
        Some(format!(r"\\?\{}", segments.join(r"\")))
    }
}

#[cfg(any(windows, test))]
fn format_unc_verbatim(rest: &str) -> Option<String> {
    let segments = clean_segments(rest)?;
    if segments.len() < 2 || matches!(segments[0], "?" | ".") {
        return None;
    }
    Some(format!(r"\\?\UNC\{}", segments.join(r"\")))
}

#[cfg(any(windows, test))]
fn format_drive_verbatim(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    if bytes.len() < 3
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || !matches!(bytes[2], b'\\' | b'/')
    {
        return None;
    }
    let drive = char::from(bytes[0]);
    let segments = clean_segments(&raw[3..])?;
    if segments.is_empty() {
        Some(format!(r"\\?\{drive}:\"))
    } else {
        Some(format!(r"\\?\{drive}:\{}", segments.join(r"\")))
    }
}

#[cfg(any(windows, test))]
fn clean_segments(rest: &str) -> Option<Vec<&str>> {
    let mut segments = Vec::new();
    for segment in rest.split(['\\', '/']) {
        if segment == ".." {
            return None;
        }
        if !segment.is_empty() && segment != "." {
            segments.push(segment);
        }
    }
    Some(segments)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::windows_verbatim_path;

    #[test]
    fn windows_verbatim_path_formats_drive_and_unc_paths_including_long_outputs() {
        for (input, expected) in [
            (r"C:\output\video.mp4", r"\\?\C:\output\video.mp4"),
            (r"d:/media/season 1/ep.mkv", r"\\?\d:\media\season 1\ep.mkv"),
            (r"C:\a\\.\b/video.mp4", r"\\?\C:\a\b\video.mp4"),
            (r"C:\", r"\\?\C:\"),
            (r"C:/", r"\\?\C:\"),
            (r"\\?\C:\output\video.mp4", r"\\?\C:\output\video.mp4"),
            (
                r"\\?\C:\output/sub\video.mp4",
                r"\\?\C:\output\sub\video.mp4",
            ),
            (r"\\?\C:\", r"\\?\C:\"),
            (
                r"\\fileserver\media\show\episode.mp4",
                r"\\?\UNC\fileserver\media\show\episode.mp4",
            ),
            (
                r"//fileserver/media/show/episode.mp4",
                r"\\?\UNC\fileserver\media\show\episode.mp4",
            ),
            (
                r"\\?\UNC\fileserver\media\show/episode.mp4",
                r"\\?\UNC\fileserver\media\show\episode.mp4",
            ),
            (
                r"\\?\unc\fileserver\media\show/episode.mp4",
                r"\\?\UNC\fileserver\media\show\episode.mp4",
            ),
            (
                r"\\?\Volume{1234-5678}\dir/out.mp4",
                r"\\?\Volume{1234-5678}\dir\out.mp4",
            ),
            (r"\\?\Volume{1234-5678}\", r"\\?\Volume{1234-5678}\"),
            (r"D:\视频\第01话.mp4", r"\\?\D:\视频\第01话.mp4"),
        ] {
            assert_eq!(
                windows_verbatim_path(Path::new(input)),
                PathBuf::from(expected),
                "input={input}"
            );
        }

        // Paths exceeding Windows MAX_PATH (260 chars) receive verbatim prefixes.
        let deep = "segment_0123456789".repeat(18);
        let long_drive = format!(r"D:\media\{deep}\output.mp4");
        assert!(long_drive.len() > 260);
        assert_eq!(
            windows_verbatim_path(Path::new(&long_drive)),
            PathBuf::from(format!(r"\\?\D:\media\{deep}\output.mp4"))
        );

        let long_unc = format!(r"\\nas\videos\{deep}\output.mp4");
        assert!(long_unc.len() > 260);
        assert_eq!(
            windows_verbatim_path(Path::new(&long_unc)),
            PathBuf::from(format!(r"\\?\UNC\nas\videos\{deep}\output.mp4"))
        );
    }

    #[test]
    fn windows_verbatim_path_leaves_device_relative_traversal_and_unix_paths_unchanged() {
        for unchanged in [
            r"\\.\pipe\videnoa",
            r"C:\a\..\b\out.mp4",
            r"\\?\C:\a\..\b\out.mp4",
            r"\\server\share\a\..\out.mp4",
            r"\\?\UNC\server\share\a\..\out.mp4",
            r"\\?\",
            r"C:relative\out.mp4",
            r"relative\out.mp4",
            r"\\server-only",
            "/mnt/media/output.mp4",
        ] {
            assert_eq!(
                windows_verbatim_path(Path::new(unchanged)),
                PathBuf::from(unchanged),
                "unchanged={unchanged}"
            );
        }
    }
}
