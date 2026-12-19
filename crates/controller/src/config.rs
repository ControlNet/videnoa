use std::net::{IpAddr, Ipv4Addr};
use std::num::{NonZeroU16, NonZeroU32};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[path = "config/atomic_file.rs"]
mod atomic_file;
#[path = "config/document.rs"]
mod document;
#[path = "config/bootstrap.rs"]
mod local;
#[path = "config/private.rs"]
mod private;
#[path = "config/raw.rs"]
mod raw;
#[path = "config/root_locator.rs"]
mod root_locator;
#[path = "config/server_override.rs"]
mod server_override;
#[path = "config/listener.rs"]
mod serving;
#[path = "config/validate.rs"]
mod validate;

#[path = "config/settings.rs"]
mod policy_dto;
#[path = "config/manager.rs"]
mod runtime_owner;
pub use local::{ConfigBootstrap, InstanceLock};
pub use policy_dto::{PolicyUpdate, SettingsRecord, SettingsUpdate};
pub use runtime_owner::ConfigManager;
pub use serving::{
    listener_channel, serve_reconfigurable, ListenerHandle, ListenerReceiver, PreparedListener,
};

use runtime_owner::first_settings_version;

/// Validates pending `data_root` and `cache_root` transitions using the same
/// acceptance checks startup applies, without creating directories or modifying
/// permissions.
pub(crate) fn validate_root_transition(
    active_data_root: &Path,
    active_cache_root: &Path,
    next_data_root: &Path,
    next_cache_root: &Path,
) -> Result<(), ConfigError> {
    let data_changing = !crate::paths::paths_equal(next_data_root, active_data_root);
    if data_changing {
        root_locator::validate_migration_destination(active_data_root, next_data_root)?;
    }
    let cache_changing = !crate::paths::paths_equal(next_cache_root, active_cache_root);
    if cache_changing {
        let mut owned_roots = root_locator::retained_sources(active_data_root)?;
        owned_roots.push(active_data_root.to_path_buf());
        root_locator::validate_cache_root_destination(
            next_cache_root,
            next_data_root,
            &owned_roots,
        )?;
    } else if data_changing
        && !crate::paths::paths_equal(next_cache_root, next_data_root)
        && crate::paths::path_contains(next_cache_root, next_data_root)
    {
        return Err(ConfigError::InvalidRoot {
            field: "paths.cache_root",
            path: next_cache_root.to_path_buf(),
            reason: "cache root must not contain data root",
        });
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ServerOverride {
    pub host: Option<IpAddr>,
    pub port: Option<NonZeroU16>,
}

const DEFAULT_MAX_ATTEMPTS: NonZeroU32 = NonZeroU32::MIN.saturating_add(4);
const SESSION_ABSOLUTE_SECONDS: u64 = 30 * 24 * 60 * 60;
const SESSION_IDLE_SECONDS: u64 = 7 * 24 * 60 * 60;
/// Longest configured duration (sessions, timeouts, retry delays), one
/// hundred years. It is no policy limit; it keeps every deadline inside the
/// dates chrono can represent.
pub const MAX_DURATION_SECONDS: u64 = 100 * 365 * 24 * 60 * 60;
const TRANSFER_TIMEOUT_SECONDS: u64 = 5 * 60;
const RETRY_MAXIMUM_SECONDS: u64 = 60;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ControllerConfig {
    pub server: ServerConfig,
    pub paths: PathConfig,
    pub auth: AuthConfig,
    pub scheduler: SchedulerConfig,
    pub timeouts: TimeoutConfig,
    pub retry: RetryConfig,
    pub iroh: IrohConfig,
    pub history: HistoryConfig,
}

/// How long finished task history is kept, read from `controller.toml`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HistoryConfig {
    /// Days after its last change that a finished task is purged; `None`
    /// keeps all history.
    pub retention_days: Option<NonZeroU32>,
}

/// iroh transport settings, read from `controller.toml` at startup.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct IrohConfig {
    /// Self-hosted relays; empty uses the public N0 relays and discovery.
    pub relay_urls: Vec<String>,
    /// Also use N0's public relays next to `relay_urls`; ignored without them.
    pub use_public_relays: bool,
}

impl IrohConfig {
    /// The relay network these settings select.
    ///
    /// # Errors
    /// Returns an error when a relay URL is invalid.
    pub fn network(&self) -> anyhow::Result<videnoa_transport::Network> {
        Ok(videnoa_transport::Network::with_relays(&self.relay_urls)?
            .including_public_relays(self.use_public_relays))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServerConfig {
    pub host: IpAddr,
    pub port: u16,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PathConfig {
    pub input_roots: Vec<PathBuf>,
    pub output_roots: Vec<PathBuf>,
    pub data_root: PathBuf,
    pub temp_root: PathBuf,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuthConfig {
    pub secure_cookie: bool,
    pub session_absolute: Duration,
    pub session_idle: Duration,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SchedulerConfig {
    pub paused: bool,
    pub default_compute_slots: NonZeroU16,
    pub prefetch_per_worker: u16,
    pub max_concurrent_uploads: NonZeroU16,
    pub max_concurrent_downloads: NonZeroU16,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TimeoutConfig {
    pub health: Duration,
    pub poll: Duration,
    pub transfer: Duration,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RetryConfig {
    pub initial: Duration,
    pub maximum: Duration,
    pub max_attempts: NonZeroU32,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("configuration file is missing or invalid: {path}")]
    MissingConfigFile { path: PathBuf },
    #[error("another Controller is already using this workspace ({path})")]
    InstanceLocked { path: PathBuf },
    #[error("configuration I/O failed at {path}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("configuration schema is invalid: {detail}")]
    Schema { detail: String },
    #[error("configuration root `{field}` is invalid at {path}: {reason}")]
    InvalidRoot {
        field: &'static str,
        path: PathBuf,
        reason: &'static str,
    },
    #[error("temporary root {temp_root} overlaps output root {output_root}")]
    OverlappingPublicationRoots {
        temp_root: PathBuf,
        output_root: PathBuf,
    },
    #[error("password hash file is missing or invalid: {path}")]
    MissingPasswordHashFile { path: PathBuf },
    #[error("password hash file does not contain an Argon2id PHC string: {path}")]
    InvalidPasswordHash { path: PathBuf },
    #[error("configuration value `{field}` must be greater than zero")]
    ZeroValue { field: &'static str },
    #[error("configuration value `{field}` ({value}) exceeds maximum {maximum}")]
    NumericOverflow {
        field: &'static str,
        value: u64,
        maximum: u64,
    },
    #[error("session idle lifetime must not exceed absolute lifetime")]
    InvalidSessionBounds,
    #[error("retry initial delay {initial} must not exceed maximum delay {maximum}")]
    InvalidRetryBounds { initial: u64, maximum: u64 },
    #[error("the start of this Controller run could not be recorded")]
    StartNotRecorded(#[source] Box<crate::persistence::PersistenceError>),
}

impl Default for ControllerConfig {
    fn default() -> Self {
        let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self {
            server: ServerConfig {
                host: IpAddr::V4(Ipv4Addr::LOCALHOST),
                port: 3001,
            },
            paths: PathConfig {
                input_roots: vec![workspace.clone()],
                output_roots: vec![workspace.clone()],
                data_root: workspace.join("data"),
                temp_root: workspace.join("data"),
            },
            auth: AuthConfig {
                secure_cookie: false,
                session_absolute: Duration::from_secs(SESSION_ABSOLUTE_SECONDS),
                session_idle: Duration::from_secs(SESSION_IDLE_SECONDS),
            },
            scheduler: SchedulerConfig {
                paused: false,
                default_compute_slots: NonZeroU16::MIN,
                prefetch_per_worker: 1,
                max_concurrent_uploads: NonZeroU16::MIN,
                max_concurrent_downloads: NonZeroU16::MIN,
            },
            timeouts: TimeoutConfig {
                health: Duration::from_secs(10),
                poll: Duration::from_secs(5),
                transfer: Duration::from_secs(TRANSFER_TIMEOUT_SECONDS),
            },
            retry: RetryConfig {
                initial: Duration::from_secs(1),
                maximum: Duration::from_secs(RETRY_MAXIMUM_SECONDS),
                max_attempts: DEFAULT_MAX_ATTEMPTS,
            },
            iroh: IrohConfig::default(),
            history: HistoryConfig::default(),
        }
    }
}
