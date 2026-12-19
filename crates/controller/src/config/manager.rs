use std::path::PathBuf;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;

use chrono::Utc;

use super::{ConfigBootstrap, ConfigError, ControllerConfig, SettingsRecord, SettingsUpdate};
use crate::persistence::CasOutcome;

#[derive(Debug)]
struct State {
    config: ControllerConfig,
    generation: u64,
    /// The last version this run may hand out, when the next run starts
    /// right above it.
    max_generation: Option<u64>,
    updated_at: chrono::DateTime<Utc>,
    config_file: Option<PathBuf>,
}

/// Shared runtime configuration. TOML is its only durable backing store.
/// The admission lock serializes configuration commits with new work admission.
#[derive(Clone, Debug)]
pub struct ConfigManager {
    state: Arc<RwLock<State>>,
    admission: Arc<tokio::sync::RwLock<()>>,
}

/// Settings versions one Controller run can hand out before reaching the
/// first version of the next run.
const VERSIONS_PER_START: u64 = 1 << 20;

/// The largest integer a browser represents exactly, the most a settings
/// version may reach.
const MAX_SETTINGS_VERSION: u64 = (1 << 53) - 1;

/// The first settings version of a Controller run that keeps its settings in
/// `controller.toml`. Each start gets its own range of versions above those
/// of every earlier start, so a browser tab left open across a restart never
/// sees a version it already knows, even when the clock went back or the
/// restart was immediate, and its next save is refused instead of
/// overwriting what the new run loaded.
pub(super) async fn first_settings_version(
    store: &crate::persistence::Store,
) -> Result<u64, ConfigError> {
    let epoch = store
        .next_settings_epoch()
        .await
        .map_err(|error| ConfigError::StartNotRecorded(Box::new(error)))?;
    epoch
        .checked_mul(VERSIONS_PER_START)
        .filter(|first| first.saturating_add(VERSIONS_PER_START - 1) <= MAX_SETTINGS_VERSION)
        .ok_or(ConfigError::NumericOverflow {
            field: "settings_version",
            value: epoch,
            maximum: MAX_SETTINGS_VERSION / VERSIONS_PER_START,
        })
}

impl Default for ConfigManager {
    fn default() -> Self {
        Self {
            state: Arc::new(RwLock::new(State {
                config: ControllerConfig::default(),
                generation: 0,
                max_generation: None,
                updated_at: Utc::now(),
                config_file: None,
            })),
            admission: Arc::new(tokio::sync::RwLock::new(())),
        }
    }
}

impl ConfigManager {
    /// Installs a startup snapshot before runtime components start.
    /// `None` supplies ephemeral configuration for embedded callers and tests.
    pub fn initialize(&self, config: ControllerConfig, workspace: Option<PathBuf>) {
        self.install(config, workspace, 0, None);
    }

    /// Installs a startup snapshot whose settings versions are the range of
    /// `VERSIONS_PER_START` versions from `first_version`, which
    /// [`first_settings_version`] reserved for this run.
    pub(crate) fn initialize_at(
        &self,
        config: ControllerConfig,
        workspace: Option<PathBuf>,
        first_version: u64,
    ) {
        let max_generation = first_version + (VERSIONS_PER_START - 1);
        self.install(config, workspace, first_version, Some(max_generation));
    }

    fn install(
        &self,
        config: ControllerConfig,
        workspace: Option<PathBuf>,
        generation: u64,
        max_generation: Option<u64>,
    ) {
        let config_file = workspace.map(|_| config.paths.data_root.join("controller.toml"));
        *self.write() = State {
            config,
            config_file,
            generation,
            max_generation,
            updated_at: Utc::now(),
        };
    }

    #[must_use]
    pub fn config(&self) -> ControllerConfig {
        self.read().config.clone()
    }

    #[must_use]
    pub fn scheduler(&self) -> super::SchedulerConfig {
        self.read().config.scheduler.clone()
    }

    pub(crate) fn admission(&self) -> Arc<tokio::sync::RwLock<()>> {
        Arc::clone(&self.admission)
    }

    /// Returns the active in-memory policy and generation, without filesystem or SQL reads.
    ///
    /// # Errors
    /// Returns an error if a policy cannot be represented by its API DTO.
    pub fn settings(&self) -> Result<SettingsRecord, ConfigError> {
        let state = self.read();
        let dto = state
            .config
            .settings_update(state.generation, state.updated_at)?;
        Ok(SettingsRecord {
            version: state.generation,
            server: dto.server,
            auth: dto.auth,
            scheduler: dto.scheduler,
            timeouts: dto.timeouts,
            retry: dto.retry,
            updated_at: dto.updated_at,
        })
    }

    /// Persists scheduler policy using runtime generation CAS and admission synchronization.
    ///
    /// # Errors
    /// Returns an error on invalid policy or failed TOML persistence; runtime stays unchanged.
    pub async fn update_settings(
        &self,
        update: &SettingsUpdate,
    ) -> Result<CasOutcome, ConfigError> {
        let _admission = self.admission.clone().write_owned().await;
        self.update_settings_locked(update)
    }

    pub(crate) fn update_settings_locked(
        &self,
        update: &SettingsUpdate,
    ) -> Result<CasOutcome, ConfigError> {
        let mut config = self.config();
        config.scheduler.paused = update.scheduler.paused;
        config.scheduler.default_compute_slots = std::num::NonZeroU16::new(
            update.scheduler.default_compute_slots.get(),
        )
        .ok_or(ConfigError::ZeroValue {
            field: "default_compute_slots",
        })?;
        config.scheduler.prefetch_per_worker = update.scheduler.prefetch_per_worker;
        config.scheduler.max_concurrent_uploads = std::num::NonZeroU16::new(
            update.scheduler.max_concurrent_uploads.get(),
        )
        .ok_or(ConfigError::ZeroValue {
            field: "max_concurrent_uploads",
        })?;
        config.scheduler.max_concurrent_downloads = std::num::NonZeroU16::new(
            update.scheduler.max_concurrent_downloads.get(),
        )
        .ok_or(ConfigError::ZeroValue {
            field: "max_concurrent_downloads",
        })?;
        config.timeouts.health = Duration::from_secs(update.timeouts.health_seconds);
        config.timeouts.poll = Duration::from_secs(update.timeouts.poll_seconds);
        config.timeouts.transfer = Duration::from_secs(update.timeouts.transfer_seconds);
        config.retry.initial = Duration::from_secs(update.retry.initial_seconds);
        config.retry.maximum = Duration::from_secs(update.retry.maximum_seconds);
        config.retry.max_attempts =
            std::num::NonZeroU32::new(update.retry.max_attempts).ok_or(ConfigError::ZeroValue {
                field: "max_attempts",
            })?;
        self.commit(config, update.expected_version)
    }

    /// Caller retains exclusive admission until dependent runtime components have been applied.
    pub(crate) fn commit(
        &self,
        config: ControllerConfig,
        expected: u64,
    ) -> Result<CasOutcome, ConfigError> {
        let mut state = self.write();
        if state.generation != expected {
            return Ok(CasOutcome::Conflict);
        }
        if let Some(maximum) = state.max_generation {
            if state.generation >= maximum {
                return Err(ConfigError::NumericOverflow {
                    field: "settings_version",
                    value: state.generation,
                    maximum,
                });
            }
        }
        let document = config.to_toml()?;
        ControllerConfig::from_toml_in(&document, std::path::Path::new("."))?;
        if let Some(config_file) = &state.config_file {
            ConfigBootstrap::persist_document_at(config_file, &document)?;
        }
        state.config = config;
        state.generation += 1;
        state.updated_at = Utc::now();
        Ok(CasOutcome::Applied {
            new_version: state.generation,
        })
    }

    pub(crate) fn pause_for_shutdown(&self) {
        let mut state = self.write();
        state.config.scheduler.paused = true;
        if state
            .max_generation
            .is_none_or(|maximum| state.generation < maximum)
        {
            state.generation += 1;
        }
    }

    fn read(&self) -> RwLockReadGuard<'_, State> {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    fn write(&self) -> RwLockWriteGuard<'_, State> {
        self.state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::{ConfigError, ConfigManager, ControllerConfig, VERSIONS_PER_START};

    #[test]
    fn a_run_stops_at_the_last_version_of_its_range() -> Result<(), Box<dyn std::error::Error>> {
        // Given: a durable run whose settings reached the last version of its range.
        let workspace = tempfile::TempDir::new()?;
        let mut config = ControllerConfig::default();
        config.paths.data_root = workspace.path().to_path_buf();
        let config_file = workspace.path().join("controller.toml");
        std::fs::write(&config_file, "unchanged")?;
        let manager = ConfigManager::default();
        manager.initialize_at(
            config.clone(),
            Some(workspace.path().to_path_buf()),
            VERSIONS_PER_START,
        );
        let last = 2 * VERSIONS_PER_START - 1;
        manager.write().generation = last;

        // When: a save and the shutdown pause try to advance it.
        let saved = manager.commit(config, last);
        manager.pause_for_shutdown();

        // Then: the save is refused before controller.toml is written, and the
        // version never enters the next run's range.
        assert!(matches!(saved, Err(ConfigError::NumericOverflow { .. })));
        assert_eq!(std::fs::read_to_string(&config_file)?, "unchanged");
        assert_eq!(manager.read().generation, last);
        assert!(manager.read().config.scheduler.paused);
        Ok(())
    }
}
