use std::fs;
use std::path::{Component, Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

use super::ConfigError;
use crate::paths::{normalize_resolved, validate_absolute};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RootExistence {
    Existing,
    Missing,
}

pub(super) fn prepare_data_root(workspace: &Path) -> Result<PathBuf, ConfigError> {
    prepare_root(&workspace.join("data"), "data_root")
}

/// Verifies that `path` is acceptable as a private Controller root without creating
/// directories or changing permissions.
pub(super) fn validate_root_location(
    path: &Path,
    field: &'static str,
) -> Result<RootExistence, ConfigError> {
    if !path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(ConfigError::InvalidRoot {
            field,
            path: path.to_path_buf(),
            reason: "path must be absolute and contain no parent traversal",
        });
    }
    if validate_absolute(path).is_err() {
        return Err(ConfigError::InvalidRoot {
            field,
            path: path.to_path_buf(),
            reason: "path must be an unambiguous absolute path",
        });
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(redirected(field, path)),
        Ok(metadata) if metadata.is_dir() => {
            require_canonical(path, field)?;
            Ok(RootExistence::Existing)
        }
        Ok(_) => Err(ConfigError::InvalidRoot {
            field,
            path: path.to_path_buf(),
            reason: "path is not a directory",
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => {
            Err(ConfigError::InvalidRoot {
                field,
                path: path.to_path_buf(),
                reason: "parent path is not a directory",
            })
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // Never create directories through a symbolic link or non-directory ancestor.
            for ancestor in path.ancestors().skip(1) {
                match fs::symlink_metadata(ancestor) {
                    Ok(metadata) if metadata.file_type().is_symlink() => {
                        return Err(redirected(field, path));
                    }
                    Ok(metadata) if !metadata.is_dir() => {
                        return Err(ConfigError::InvalidRoot {
                            field,
                            path: path.to_path_buf(),
                            reason: "parent path is not a directory",
                        });
                    }
                    Ok(_) => {
                        require_canonical(ancestor, field)?;
                        return Ok(RootExistence::Missing);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => {
                        return Err(ConfigError::InvalidRoot {
                            field,
                            path: path.to_path_buf(),
                            reason: "parent path is not a directory",
                        });
                    }
                    Err(source) => {
                        return Err(ConfigError::Io {
                            path: ancestor.to_path_buf(),
                            source,
                        });
                    }
                }
            }
            Err(ConfigError::InvalidRoot {
                field,
                path: path.to_path_buf(),
                reason: "parent path does not exist",
            })
        }
        Err(source) => Err(ConfigError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

pub(super) fn prepare_root(path: &Path, field: &'static str) -> Result<PathBuf, ConfigError> {
    if validate_root_location(path, field)? == RootExistence::Missing {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        builder.mode(0o700);
        builder.create(path).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        require_canonical(path, field)?;
    }
    make_private_directory(path)?;
    Ok(path.to_path_buf())
}

/// Rejects a path whose canonical form differs, such as one that passes through a
/// symbolic link. Windows `canonicalize` returns verbatim `\\?\` paths, so both sides
/// are compared in their plain spelling.
fn require_canonical(path: &Path, field: &'static str) -> Result<(), ConfigError> {
    let canonical = fs::canonicalize(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if normalize_resolved(canonical) != normalize_resolved(path.to_path_buf()) {
        return Err(ConfigError::InvalidRoot {
            field,
            path: path.to_path_buf(),
            reason: "path must be canonical: no symbolic links and no alternate spelling",
        });
    }
    Ok(())
}

pub(super) fn prepare_config_file(path: &Path) -> Result<(), ConfigError> {
    reject_symlink(path, "config_file")?;
    #[cfg(unix)]
    match fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(ConfigError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    }
    Ok(())
}

fn make_private_directory(path: &Path) -> Result<(), ConfigError> {
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|source| {
        ConfigError::Io {
            path: path.to_path_buf(),
            source,
        }
    })?;
    Ok(())
}

fn reject_symlink(path: &Path, field: &'static str) -> Result<(), ConfigError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(redirected(field, path)),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(ConfigError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn redirected(field: &'static str, path: &Path) -> ConfigError {
    ConfigError::InvalidRoot {
        field,
        path: path.to_path_buf(),
        reason: "symbolic links are not allowed",
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn root_under_a_symlinked_ancestor_is_rejected_before_any_change(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::TempDir::new()?;
        let base = std::fs::canonicalize(directory.path())?;
        let real = base.join("real");
        std::fs::create_dir(&real)?;
        std::os::unix::fs::symlink(&real, base.join("link"))?;

        // A missing root is not created through the link.
        let missing = super::prepare_root(&base.join("link/new/data"), "data_root");
        assert!(matches!(
            missing,
            Err(super::ConfigError::InvalidRoot { .. })
        ));
        assert!(!real.join("new").exists());

        // An existing directory behind the link keeps its mode.
        let existing = real.join("media");
        std::fs::create_dir(&existing)?;
        std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o755))?;
        let result = super::prepare_root(&base.join("link/media"), "paths.cache_root");
        assert!(matches!(
            result,
            Err(super::ConfigError::InvalidRoot { .. })
        ));
        assert_eq!(
            std::fs::metadata(&existing)?.permissions().mode() & 0o777,
            0o755
        );
        Ok(())
    }
    // A plain absolute root such as `D:\videnoa` must work even though Windows
    // `canonicalize` spells it `\\?\D:\videnoa`.
    #[cfg(windows)]
    #[test]
    fn plain_absolute_windows_root_is_accepted() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::TempDir::new()?;
        // The runner's TEMP may use 8.3 short names; the canonical form spells them out.
        let canonical = std::fs::canonicalize(directory.path())?;
        let plain = crate::paths::normalize_resolved(canonical.clone()).join("data");
        assert_ne!(plain, canonical.join("data"));

        assert_eq!(super::prepare_root(&plain, "data_root")?, plain);
        assert_eq!(super::prepare_root(&plain, "data_root")?, plain);
        Ok(())
    }
}
