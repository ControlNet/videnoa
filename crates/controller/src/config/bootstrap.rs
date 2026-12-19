use std::fs;
use std::path::{Path, PathBuf};

use super::{atomic_file, private, root_locator, ConfigError, ControllerConfig};
use crate::persistence::Store;

/// Exclusive ownership of a workspace's Controller data for as long as it is
/// held, so a second Controller cannot migrate or open the same database.
///
/// It unlocks on drop: `flock(2)` locks belong to the open file description,
/// and a child forked by another thread keeps a copy of it until it execs, so
/// closing the file alone can leave the lock held after its owner is gone.
#[derive(Debug)]
pub struct InstanceLock(fs::File);

impl Drop for InstanceLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

#[derive(Clone, Debug)]
pub struct ConfigBootstrap {
    config: ControllerConfig,
    workspace: PathBuf,
    retained_private_roots: Vec<PathBuf>,
    config_file: PathBuf,
    source: String,
}

impl ConfigBootstrap {
    /// Opens the workspace-local configuration, creating defaults when needed.
    ///
    /// # Errors
    /// Returns an error when the workspace cannot be canonicalized, the data directory or
    /// configuration file cannot be written, or the configuration document is invalid.
    pub fn open(workspace: &Path) -> Result<Self, ConfigError> {
        let workspace = fs::canonicalize(workspace).map_err(|source| ConfigError::Io {
            path: workspace.to_path_buf(),
            source,
        })?;
        let bootstrap_root = private::prepare_data_root(&workspace)?;
        let located_root = root_locator::load(&bootstrap_root)?;
        if let Some(located_root) = &located_root {
            require_existing_data_root(located_root)?;
        }
        // A located root that is not the workspace one is a moved DATA ROOT: its
        // configuration exists, unless the volume holding it is not mounted.
        let mut located_elsewhere = located_root
            .as_ref()
            .is_some_and(|root| !crate::paths::paths_equal(root, &bootstrap_root));
        let mut active_data_root = located_root.unwrap_or_else(|| bootstrap_root.clone());
        let mut visited = std::collections::HashSet::new();

        loop {
            if !visited.insert(active_data_root.clone()) {
                return Err(ConfigError::InvalidRoot {
                    field: "paths.data_root",
                    path: active_data_root,
                    reason: "data root configuration contains a cycle",
                });
            }
            // Checked before the root is prepared: the mount point of a volume
            // that is not mounted may not be ours to change.
            if std::mem::take(&mut located_elsewhere)
                && fs::symlink_metadata(active_data_root.join("controller.toml"))
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
            {
                return Err(ConfigError::InvalidRoot {
                    field: "data_root_locator",
                    path: active_data_root,
                    reason: "configured data root has no controller.toml; is its volume mounted?",
                });
            }
            let prepared_active_root = private::prepare_root(&active_data_root, "data_root")?;
            let config_file = prepared_active_root.join("controller.toml");
            private::prepare_config_file(&config_file)?;
            let existing = match fs::read_to_string(&config_file) {
                Ok(source) => Some(source),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(source) => {
                    return Err(ConfigError::Io {
                        path: config_file,
                        source,
                    });
                }
            };
            let source = match existing {
                Some(source) if !source.trim().is_empty() => source,
                Some(_) | None => {
                    let mut config = ControllerConfig::for_workspace(&workspace)?;
                    config.paths.data_root.clone_from(&prepared_active_root);
                    config.paths.temp_root.clone_from(&prepared_active_root);
                    let source = config.to_toml()?;
                    atomic_file::replace(&config_file, &source)?;
                    source
                }
            };
            let config = ControllerConfig::from_toml_in_with_path_defaults(
                &source,
                &workspace,
                &prepared_active_root,
                &prepared_active_root,
            )?;
            let data_root = config.paths.data_root.clone();
            if data_root == prepared_active_root {
                let mut retained_private_roots = root_locator::retained_sources(&data_root)?;
                if bootstrap_root != data_root && !retained_private_roots.contains(&bootstrap_root)
                {
                    retained_private_roots.push(bootstrap_root.clone());
                }
                root_locator::prepare_cache_root(
                    &config.paths.temp_root,
                    &data_root,
                    &retained_private_roots,
                )?;
                root_locator::persist(&bootstrap_root, &data_root)?;
                return Ok(Self {
                    config,
                    workspace,
                    retained_private_roots,
                    config_file,
                    source,
                });
            }
            root_locator::migrate_data_root(&prepared_active_root, &data_root)?;
            root_locator::persist(&bootstrap_root, &data_root)?;
            active_data_root = data_root;
        }
    }

    /// Takes exclusive ownership of the workspace's Controller data until the
    /// returned lock is dropped. Take it before [`Self::open`], which may move
    /// the data, and hold it until the database is closed.
    ///
    /// # Errors
    /// Returns [`ConfigError::InstanceLocked`] when another process holds it,
    /// or an error when the data directory or lock file is unusable.
    pub fn lock_instance(workspace: &Path) -> Result<InstanceLock, ConfigError> {
        let path = Self::prepare_data_root(workspace)?.join(root_locator::INSTANCE_LOCK);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if !metadata.is_file() => {
                return Err(ConfigError::InvalidRoot {
                    field: "instance_lock",
                    path,
                    reason: "path is not a regular file",
                });
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => return Err(ConfigError::Io { path, source }),
        }
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(&path).map_err(|source| ConfigError::Io {
            path: path.clone(),
            source,
        })?;
        match file.try_lock() {
            Ok(()) => Ok(InstanceLock(file)),
            Err(fs::TryLockError::WouldBlock) => Err(ConfigError::InstanceLocked { path }),
            Err(fs::TryLockError::Error(source)) => Err(ConfigError::Io { path, source }),
        }
    }

    /// Prepares the private workspace-local data boundary without reading configuration.
    ///
    /// # Errors
    /// Returns an error when the workspace or data directory is redirected or inaccessible.
    pub fn prepare_data_root(workspace: &Path) -> Result<PathBuf, ConfigError> {
        let workspace = fs::canonicalize(workspace).map_err(|source| ConfigError::Io {
            path: workspace.to_path_buf(),
            source,
        })?;
        private::prepare_data_root(&workspace)
    }

    #[must_use]
    pub const fn config(&self) -> &ControllerConfig {
        &self.config
    }

    #[must_use]
    pub fn into_config(self) -> ControllerConfig {
        self.config
    }

    #[must_use]
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// Returns prior data roots that still contain private Controller state.
    #[must_use]
    pub fn retained_private_roots(&self) -> &[PathBuf] {
        &self.retained_private_roots
    }

    #[must_use]
    pub fn config_file(&self) -> &Path {
        &self.config_file
    }

    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Atomically replaces the workspace-local configuration file.
    ///
    /// # Errors
    /// Returns an error when the configuration cannot be written or synchronized.
    pub fn persist(&self, source: &str) -> Result<(), ConfigError> {
        atomic_file::replace(&self.config_file, source)
    }

    /// Repairs the workspace-local configuration file from durable content.
    ///
    /// # Errors
    /// Returns an error when the data directory or configuration cannot be written or synchronized.
    pub fn persist_document(workspace: &Path, source: &str) -> Result<(), ConfigError> {
        let workspace = fs::canonicalize(workspace).map_err(|source| ConfigError::Io {
            path: workspace.to_path_buf(),
            source,
        })?;
        let data_root = private::prepare_data_root(&workspace)?;
        atomic_file::replace(&data_root.join("controller.toml"), source)
    }

    pub(crate) fn persist_document_at(path: &Path, source: &str) -> Result<(), ConfigError> {
        atomic_file::replace(path, source)
    }

    /// Installs the startup TOML snapshot into the shared runtime manager.
    /// `SQLite` holds no configuration; it only counts starts, so that the
    /// settings versions of this run follow every version an earlier run
    /// handed out.
    ///
    /// # Errors
    /// Returns an error when the runtime configuration cannot be initialized.
    pub async fn initialize(&self, store: &Store) -> Result<ControllerConfig, ConfigError> {
        let first_version = super::first_settings_version(store).await?;
        store.config_manager().initialize_at(
            self.config.clone(),
            Some(self.workspace.clone()),
            first_version,
        );
        Ok(self.config.clone())
    }
}

fn require_existing_data_root(path: &Path) -> Result<(), ConfigError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(ConfigError::InvalidRoot {
                field: "data_root_locator",
                path: path.to_path_buf(),
                reason: "configured data root is unavailable",
            })
        }
        Err(source) => Err(ConfigError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}
