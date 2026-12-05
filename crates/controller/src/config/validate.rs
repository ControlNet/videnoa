use std::num::{NonZeroU16, NonZeroU32};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use super::raw::{RawControllerConfig, RawIrohConfig};

/// Longest history retention, one hundred years.
const MAX_RETENTION_DAYS: u64 = 36_500;
use super::{
    AuthConfig, ConfigError, ControllerConfig, HistoryConfig, IrohConfig, PathConfig, RetryConfig,
    SchedulerConfig, ServerConfig, TimeoutConfig, MAX_SESSION_SECONDS,
};

pub(super) fn build_config(
    raw: &RawControllerConfig,
    workspace: &Path,
) -> Result<ControllerConfig, ConfigError> {
    let session_absolute = session_duration(
        "auth.session_absolute_seconds",
        raw.auth.session_absolute_seconds,
    )?;
    let session_idle =
        session_duration("auth.session_idle_seconds", raw.auth.session_idle_seconds)?;
    if session_idle > session_absolute {
        return Err(ConfigError::InvalidSessionBounds);
    }
    let initial = positive_duration("retry.initial_seconds", raw.retry.initial_seconds)?;
    let maximum = positive_duration("retry.maximum_seconds", raw.retry.maximum_seconds)?;
    if initial > maximum {
        return Err(ConfigError::InvalidRetryBounds {
            initial: raw.retry.initial_seconds,
            maximum: raw.retry.maximum_seconds,
        });
    }
    Ok(ControllerConfig {
        server: ServerConfig {
            host: raw.server.host,
            port: positive_u16("server.port", raw.server.port)?,
        },
        paths: PathConfig {
            input_roots: vec![workspace.to_path_buf()],
            output_roots: vec![workspace.to_path_buf()],
            data_root: configured_root("paths.data_root", &raw.paths.data_root, workspace)?,
            temp_root: configured_root("paths.cache_root", &raw.paths.cache_root, workspace)?,
        },
        auth: AuthConfig {
            secure_cookie: raw.auth.secure_cookie,
            session_absolute,
            session_idle,
        },
        scheduler: SchedulerConfig {
            paused: raw.scheduler.paused,
            default_compute_slots: positive_nonzero_u16(
                "scheduler.default_compute_slots",
                raw.scheduler.default_compute_slots,
            )?,
            prefetch_per_worker: checked_u16(
                "scheduler.prefetch_per_worker",
                raw.scheduler.prefetch_per_worker,
            )?,
            max_concurrent_uploads: positive_nonzero_u16(
                "scheduler.max_concurrent_uploads",
                raw.scheduler.max_concurrent_uploads,
            )?,
            max_concurrent_downloads: positive_nonzero_u16(
                "scheduler.max_concurrent_downloads",
                raw.scheduler.max_concurrent_downloads,
            )?,
        },
        timeouts: TimeoutConfig {
            health: positive_duration("timeouts.health_seconds", raw.timeouts.health)?,
            poll: positive_duration("timeouts.poll_seconds", raw.timeouts.poll)?,
            transfer: positive_duration("timeouts.transfer_seconds", raw.timeouts.transfer)?,
        },
        retry: RetryConfig {
            initial,
            maximum,
            max_attempts: positive_nonzero_u32("retry.max_attempts", raw.retry.max_attempts)?,
        },
        iroh: iroh(&raw.iroh)?,
        history: HistoryConfig {
            retention_days: raw
                .history
                .retention_days
                .map(|days| retention_days("history.retention_days", days))
                .transpose()?,
        },
    })
}

/// The configured relays, checked the way the transport will parse them.
fn iroh(raw: &RawIrohConfig) -> Result<IrohConfig, ConfigError> {
    let iroh = IrohConfig {
        relay_urls: raw.relay_urls.clone(),
        use_public_relays: raw.use_public_relays,
    };
    iroh.network().map_err(|error| ConfigError::Schema {
        detail: format!("iroh.relay_urls: {error:#}"),
    })?;
    Ok(iroh)
}

fn configured_root(
    field: &'static str,
    configured: &Path,
    workspace: &Path,
) -> Result<PathBuf, ConfigError> {
    if configured.as_os_str().is_empty() {
        return Err(ConfigError::InvalidRoot {
            field,
            path: configured.to_path_buf(),
            reason: "path must not be empty",
        });
    }
    let absolute = if configured.is_absolute() {
        configured.to_path_buf()
    } else {
        workspace.join(configured)
    };
    if absolute
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(ConfigError::InvalidRoot {
            field,
            path: absolute,
            reason: "parent traversal is not allowed",
        });
    }
    Ok(absolute.components().collect())
}

fn positive_duration(field: &'static str, value: u64) -> Result<Duration, ConfigError> {
    if value == 0 {
        return Err(ConfigError::ZeroValue { field });
    }
    Ok(Duration::from_secs(value))
}

fn session_duration(field: &'static str, value: u64) -> Result<Duration, ConfigError> {
    if value > MAX_SESSION_SECONDS {
        return Err(ConfigError::NumericOverflow {
            field,
            value,
            maximum: MAX_SESSION_SECONDS,
        });
    }
    positive_duration(field, value)
}

fn retention_days(field: &'static str, value: u64) -> Result<NonZeroU32, ConfigError> {
    if value > MAX_RETENTION_DAYS {
        return Err(ConfigError::NumericOverflow {
            field,
            value,
            maximum: MAX_RETENTION_DAYS,
        });
    }
    positive_nonzero_u32(field, value)
}

fn checked_u16(field: &'static str, value: u64) -> Result<u16, ConfigError> {
    u16::try_from(value).map_err(|_| ConfigError::NumericOverflow {
        field,
        value,
        maximum: u64::from(u16::MAX),
    })
}

fn positive_u16(field: &'static str, value: u64) -> Result<u16, ConfigError> {
    let value = checked_u16(field, value)?;
    if value == 0 {
        return Err(ConfigError::ZeroValue { field });
    }
    Ok(value)
}

fn positive_nonzero_u16(field: &'static str, value: u64) -> Result<NonZeroU16, ConfigError> {
    NonZeroU16::new(positive_u16(field, value)?).ok_or(ConfigError::ZeroValue { field })
}

fn positive_nonzero_u32(field: &'static str, value: u64) -> Result<NonZeroU32, ConfigError> {
    let value = u32::try_from(value).map_err(|_| ConfigError::NumericOverflow {
        field,
        value,
        maximum: u64::from(u32::MAX),
    })?;
    NonZeroU32::new(value).ok_or(ConfigError::ZeroValue { field })
}
