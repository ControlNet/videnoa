use std::path::{Component, Path};
use std::time::Duration;

use crate::config::{
    AuthConfig, ControllerConfig, IrohConfig, PathConfig, RetryConfig, SchedulerConfig,
    ServerConfig, TimeoutConfig, MAX_SESSION_SECONDS,
};
use crate::domain::SettingsUpdateRequest;

use super::OperationsError;

const MAX_DURATION_SECONDS: u64 = 7 * 24 * 60 * 60;
const MAX_RETRY_ATTEMPTS: u32 = 100;

/// Applies a settings request to `current`. Settings outside the API, such as
/// workspace roots and history retention, and iroh relays the request omits
/// are kept.
pub(super) fn build_config(
    current: &ControllerConfig,
    request: &SettingsUpdateRequest,
) -> Result<ControllerConfig, OperationsError> {
    let paths = &current.paths;
    let iroh = request.iroh.as_ref().map_or_else(
        || current.iroh.clone(),
        |iroh| IrohConfig {
            relay_urls: iroh.relay_urls.clone(),
            use_public_relays: iroh.use_public_relays,
        },
    );
    Ok(ControllerConfig {
        server: ServerConfig {
            host: request.server.host,
            port: request.server.port,
        },
        paths: PathConfig {
            input_roots: paths.input_roots.clone(),
            output_roots: paths.output_roots.clone(),
            data_root: request.paths.data_root.components().collect(),
            temp_root: request.paths.cache_root.components().collect(),
        },
        auth: AuthConfig {
            secure_cookie: request.auth.secure_cookie,
            session_absolute: Duration::from_secs(request.auth.session_absolute_seconds),
            session_idle: Duration::from_secs(request.auth.session_idle_seconds),
        },
        scheduler: SchedulerConfig {
            paused: request.scheduler.paused,
            default_compute_slots: nonzero_u16(request.scheduler.default_compute_slots.get())?,
            prefetch_per_worker: request.scheduler.prefetch_per_worker,
            max_concurrent_uploads: nonzero_u16(request.scheduler.max_concurrent_uploads.get())?,
            max_concurrent_downloads: nonzero_u16(
                request.scheduler.max_concurrent_downloads.get(),
            )?,
        },
        timeouts: TimeoutConfig {
            health: Duration::from_secs(request.timeouts.health_seconds),
            poll: Duration::from_secs(request.timeouts.poll_seconds),
            transfer: Duration::from_secs(request.timeouts.transfer_seconds),
        },
        retry: RetryConfig {
            initial: Duration::from_secs(request.retry.initial_seconds),
            maximum: Duration::from_secs(request.retry.maximum_seconds),
            max_attempts: std::num::NonZeroU32::new(request.retry.max_attempts)
                .ok_or(OperationsError::InvalidRequest)?,
        },
        iroh,
        history: current.history,
    })
}

pub(super) fn validate(request: &SettingsUpdateRequest) -> Result<(), OperationsError> {
    if let Some(iroh) = &request.iroh {
        videnoa_transport::Network::with_relays(&iroh.relay_urls).map_err(|_| {
            OperationsError::InvalidField("iroh", "relay URLs must be valid http or https URLs")
        })?;
    }
    validate_path("paths.data_root", &request.paths.data_root)?;
    validate_path("paths.cache_root", &request.paths.cache_root)?;
    if request.server.port == 0 {
        return Err(OperationsError::InvalidField(
            "server.port",
            "value must be greater than zero",
        ));
    }
    validate_session_duration(
        "session_absolute_seconds",
        request.auth.session_absolute_seconds,
    )?;
    validate_session_duration("session_idle_seconds", request.auth.session_idle_seconds)?;
    if request.auth.session_idle_seconds > request.auth.session_absolute_seconds {
        return Err(OperationsError::InvalidField(
            "auth",
            "idle lifetime must not exceed absolute lifetime",
        ));
    }
    validate_duration("health_seconds", request.timeouts.health_seconds)?;
    validate_duration("poll_seconds", request.timeouts.poll_seconds)?;
    validate_duration("transfer_seconds", request.timeouts.transfer_seconds)?;
    validate_duration("retry.initial_seconds", request.retry.initial_seconds)?;
    validate_duration("retry.maximum_seconds", request.retry.maximum_seconds)?;
    if request.retry.initial_seconds > request.retry.maximum_seconds {
        return Err(OperationsError::InvalidField(
            "retry",
            "initial delay must not exceed maximum delay",
        ));
    }
    if request.retry.max_attempts == 0 || request.retry.max_attempts > MAX_RETRY_ATTEMPTS {
        return Err(OperationsError::InvalidField(
            "max_attempts",
            "value must be between 1 and 100",
        ));
    }
    Ok(())
}

fn validate_path(field: &'static str, path: &Path) -> Result<(), OperationsError> {
    if path.as_os_str().is_empty() || !path.is_absolute() {
        return Err(OperationsError::InvalidField(
            field,
            "path must be absolute",
        ));
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(OperationsError::InvalidField(
            field,
            "parent traversal is not allowed",
        ));
    }
    if crate::paths::validate_absolute(path).is_err() {
        return Err(OperationsError::InvalidField(
            field,
            "path must be an unambiguous absolute path",
        ));
    }
    Ok(())
}

fn nonzero_u16(value: u16) -> Result<std::num::NonZeroU16, OperationsError> {
    std::num::NonZeroU16::new(value).ok_or(OperationsError::InvalidRequest)
}

fn validate_duration(field: &'static str, value: u64) -> Result<(), OperationsError> {
    if value == 0 || value > MAX_DURATION_SECONDS {
        return Err(OperationsError::InvalidField(
            field,
            "value must be between one second and seven days",
        ));
    }
    Ok(())
}

fn validate_session_duration(field: &'static str, value: u64) -> Result<(), OperationsError> {
    if value == 0 || value > MAX_SESSION_SECONDS {
        return Err(OperationsError::InvalidField(
            field,
            "value must be between one second and one hundred years",
        ));
    }
    Ok(())
}
