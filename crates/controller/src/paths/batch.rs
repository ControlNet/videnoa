use std::path::{Component, Path, PathBuf};

use cap_std::fs::Dir;
use glob::{MatchOptions, Pattern};

use super::{PathCapabilities, PathError, Root};

const MAX_ENTRIES: usize = 20_000;
const MAX_MATCHES: usize = 500;
const MAX_DEPTH: usize = 64;

impl PathCapabilities {
    // Preview checks metadata only. Full content identity is captured at task intake.
    pub(crate) fn check_preview_input(&self, path: &Path) -> Result<(), PathError> {
        let path = self.media_path(path, &self.inputs)?;
        let (root, relative) = super::root::select_root(&self.inputs, &path)?;
        let file = root.open_file(&relative, false)?;
        let metadata = file
            .metadata()
            .map_err(|source| super::io_error(&path, source))?;
        if !metadata.is_file() {
            return Err(PathError::InputNotRegular { path });
        }
        root.ensure_current()
    }

    pub(crate) fn match_inputs(&self, pattern: &str) -> Result<Vec<PathBuf>, &'static str> {
        if pattern.is_empty() || pattern.len() > 4096 || pattern.contains('\0') {
            return Err("Enter an input pattern of 1 to 4096 bytes.");
        }
        let absolute = self
            .media_spelling(Path::new(pattern), &self.inputs)
            .map_err(|_| "Input pattern is unsafe or points into private Controller storage.")?;
        let mut base = PathBuf::new();
        let mut segments = Vec::new();
        for component in absolute.components() {
            match component {
                Component::Prefix(_) | Component::RootDir if segments.is_empty() => {
                    base.push(component);
                }
                Component::Normal(name) => {
                    let name = name.to_str().ok_or("Input pattern must be UTF-8.")?;
                    if segments.is_empty() && !name.contains(['*', '?', '[', '{', '}']) {
                        base.push(name);
                    } else {
                        segments.push(name.to_owned());
                    }
                }
                _ => return Err("Parent traversal and ambiguous paths are not allowed."),
            }
        }
        if segments.is_empty() {
            self.check_preview_input(&base)
                .map_err(|_| "Input must be a safe, accessible regular file.")?;
            return Ok(vec![base]);
        }
        // Parse the caller's glob before resolving aliases: target directory names
        // may themselves contain literal brackets or braces.
        let base = self
            .media_path(&base, &self.inputs)
            .map_err(|_| "Input directory is private or unavailable.")?;
        let patterns = segments
            .iter()
            .map(|segment| super::batch_pattern::compile(segment))
            .collect::<Result<Vec<_>, _>>()?;
        let root = Root::open(&base).map_err(|_| "Input directory is unsafe or unavailable.")?;
        let directory = root
            .clone_directory()
            .map_err(|_| "Input directory is unavailable.")?;
        let mut scan = Scan {
            paths: self,
            entries: 0,
            matches: std::collections::BTreeSet::new(),
            visited: std::collections::HashSet::new(),
        };
        scan.walk(&directory, &base, &segments, &patterns, 0, 0)?;
        root.ensure_current()
            .map_err(|_| "Input directory changed while scanning.")?;
        self.check_ready()
            .map_err(|_| "Controller paths changed while scanning.")?;
        Ok(scan.matches.into_iter().collect())
    }
}

struct Scan<'a> {
    paths: &'a PathCapabilities,
    entries: usize,
    matches: std::collections::BTreeSet<PathBuf>,
    visited: std::collections::HashSet<(PathBuf, usize)>,
}

impl Scan<'_> {
    fn walk(
        &mut self,
        directory: &Dir,
        path: &Path,
        segments: &[String],
        patterns: &[Vec<Pattern>],
        index: usize,
        depth: usize,
    ) -> Result<(), &'static str> {
        if depth > MAX_DEPTH {
            return Err("Pattern exceeds 64 directory levels. Narrow the input pattern.");
        }
        if !self.visited.insert((path.to_owned(), index)) {
            return Ok(());
        }
        let recursive = segments[index] == "**";
        if recursive && index + 1 < segments.len() {
            self.walk(directory, path, segments, patterns, index + 1, depth)?;
        }
        let entries = match directory.entries() {
            Ok(entries) => entries,
            Err(source) if depth > 0 && source.kind() == std::io::ErrorKind::PermissionDenied => {
                return Ok(());
            }
            Err(_) => return Err("A matched directory cannot be read."),
        };
        for entry in entries {
            self.entries += 1;
            if self.entries > MAX_ENTRIES {
                return Err("Pattern exceeds 20000 scanned entries. Narrow the input pattern.");
            }
            let entry =
                entry.map_err(|_| "A directory changed or became unreadable during preview.")?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let matches = recursive
                || patterns[index].iter().any(|pattern| {
                    pattern.matches_with(
                        name,
                        MatchOptions {
                            case_sensitive: !cfg!(windows),
                            require_literal_separator: true,
                            require_literal_leading_dot: true,
                        },
                    )
                });
            if !matches {
                continue;
            }
            let Ok(child) = self.paths.media_path(&path.join(name), &self.paths.inputs) else {
                continue;
            };
            let metadata = match std::fs::symlink_metadata(&child) {
                Ok(metadata) => metadata,
                Err(error) if depth > 0 && error.kind() == std::io::ErrorKind::PermissionDenied => {
                    continue;
                }
                Err(_) => return Err("A matched path changed while scanning."),
            };
            if metadata.file_type().is_symlink() {
                return Err("A matched path changed while scanning.");
            }
            if metadata.is_file() && index + 1 == segments.len() {
                self.matches.insert(child);
                if self.matches.len() > MAX_MATCHES {
                    return Err("Pattern matches more than 500 files. Narrow the input pattern.");
                }
            } else if metadata.is_dir() && (recursive || index + 1 < segments.len()) {
                let nested_root = match Root::open(&child) {
                    Ok(root) => root,
                    Err(PathError::Io { source, .. })
                        if source.kind() == std::io::ErrorKind::PermissionDenied =>
                    {
                        continue;
                    }
                    Err(_) => return Err("A matched directory is unsafe or unavailable."),
                };
                let nested = match nested_root.clone_directory() {
                    Ok(directory) => directory,
                    Err(PathError::Io { source, .. })
                        if source.kind() == std::io::ErrorKind::PermissionDenied =>
                    {
                        continue;
                    }
                    Err(_) => return Err("A matched directory is unavailable."),
                };
                self.walk(
                    &nested,
                    &child,
                    segments,
                    patterns,
                    if recursive { index } else { index + 1 },
                    depth + 1,
                )?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn recursive_match_skips_unreadable_directory_and_private_links(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        struct RestoreMode(std::path::PathBuf, u32);
        impl Drop for RestoreMode {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(self.1));
            }
        }

        let directory = tempfile::TempDir::new()?;
        let base = std::fs::canonicalize(directory.path())?;
        let input = base.join("input");
        let output = base.join("output");
        let data_root = base.join("data");
        let temp_root = base.join("temp");
        for path in [&input, &output, &data_root, &temp_root] {
            std::fs::create_dir(path)?;
        }
        let ok_dir = input.join("a");
        let locked_dir = input.join("locked");
        std::fs::create_dir_all(&ok_dir)?;
        std::fs::create_dir_all(&locked_dir)?;
        let ok_file = ok_dir.join("ok.mkv");
        std::fs::write(&ok_file, b"ok")?;
        std::fs::write(locked_dir.join("secret.mkv"), b"secret")?;
        std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o000))?;
        let _restore_locked = RestoreMode(locked_dir.clone(), 0o700);

        let capabilities = super::PathCapabilities::open(&crate::config::PathConfig {
            input_roots: vec![input.clone()],
            output_roots: vec![output],
            data_root: data_root.clone(),
            temp_root,
        })?;

        let matches = capabilities.match_inputs(&format!("{}/**/*.mkv", input.display()))?;
        assert_eq!(matches, vec![ok_file.clone()]);

        let shallow_matches = capabilities.match_inputs(&format!("{}/*/*.mkv", input.display()))?;
        assert_eq!(shallow_matches, vec![ok_file.clone()]);

        // Symlink pointing into private Controller storage must not expose its files.
        std::fs::write(data_root.join("private.mkv"), b"private")?;
        std::os::unix::fs::symlink(&data_root, input.join("private_link"))?;
        let matches = capabilities.match_inputs(&format!("{}/**/*.mkv", input.display()))?;
        assert_eq!(matches, vec![ok_file]);

        // Unreadable base directory itself must still fail.
        let _restore_input = RestoreMode(input.clone(), 0o700);
        std::fs::set_permissions(&input, std::fs::Permissions::from_mode(0o000))?;
        assert!(capabilities
            .match_inputs(&format!("{}/**/*.mkv", input.display()))
            .is_err());
        Ok(())
    }
}
