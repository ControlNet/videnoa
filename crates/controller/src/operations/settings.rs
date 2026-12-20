use axum::extract::rejection::JsonRejection;
use axum::extract::State;
use axum::Json;
use chrono::Utc;
use std::net::SocketAddr;

use crate::config::PreparedListener;
use crate::domain::{
    IrohSettingsResponse, SettingsPaths, SettingsResponse, SettingsUpdateRequest, TaskActionRequest,
};
use crate::persistence::{CasOutcome, SettingsRecord};

use super::request_failure::OperationsError;
use super::OperationsState;

#[path = "settings/validate.rs"]
mod validate_request;

#[cfg(test)]
#[path = "settings/tests.rs"]
mod tests;

pub(super) async fn get(
    State(state): State<OperationsState>,
) -> Result<Json<SettingsResponse>, OperationsError> {
    current(&state).map(Json)
}

pub(super) async fn update(
    State(state): State<OperationsState>,
    payload: Result<Json<SettingsUpdateRequest>, JsonRejection>,
) -> Result<Json<SettingsResponse>, OperationsError> {
    let Json(request) = payload.map_err(|_| OperationsError::InvalidRequest)?;
    validate_request::validate(&request)?;
    apply(&state, request).await
}

pub(super) async fn pause(
    State(state): State<OperationsState>,
    payload: Result<Json<TaskActionRequest>, JsonRejection>,
) -> Result<Json<SettingsResponse>, OperationsError> {
    set_paused(&state, payload, true).await
}

pub(super) async fn resume(
    State(state): State<OperationsState>,
    payload: Result<Json<TaskActionRequest>, JsonRejection>,
) -> Result<Json<SettingsResponse>, OperationsError> {
    set_paused(&state, payload, false).await
}

async fn set_paused(
    state: &OperationsState,
    payload: Result<Json<TaskActionRequest>, JsonRejection>,
    paused: bool,
) -> Result<Json<SettingsResponse>, OperationsError> {
    let Json(action) = payload.map_err(|_| OperationsError::InvalidRequest)?;
    let record = state
        .store
        .config_manager()
        .settings()
        .map_err(|_| OperationsError::Internal)?;
    let mut scheduler = record.scheduler;
    scheduler.paused = paused;
    apply(
        state,
        SettingsUpdateRequest {
            version: action.version,
            paths: configured_paths(state),
            server: record.server,
            auth: record.auth,
            scheduler,
            timeouts: record.timeouts,
            retry: record.retry,
            iroh: None,
        },
    )
    .await
}

async fn apply(
    state: &OperationsState,
    request: SettingsUpdateRequest,
) -> Result<Json<SettingsResponse>, OperationsError> {
    let _serialized = state.settings_lock.lock().await;
    let record = state
        .store
        .config_manager()
        .settings()
        .map_err(|_| OperationsError::Internal)?;
    if record.version != request.version {
        return Err(OperationsError::Conflict(
            "settings changed since they were read",
        ));
    }
    validate_path_transition(state, &request)?;
    // Fields the request omits keep their saved values, not the startup ones.
    let saved = state.store.config_manager().config();
    let config = validate_request::build_config(&saved, &request)?;
    let prepared = prepare_listener(&record, &request, state.listener.is_some()).await?;
    let handoff = match (prepared, &state.listener) {
        (Some(prepared), Some(listener)) => Some(
            listener
                .prepare_handoff(prepared)
                .await
                .map_err(|_| OperationsError::InvalidField("server", "HTTP listener stopped"))?,
        ),
        _ => None,
    };
    let update = config
        .settings_update(request.version, Utc::now())
        .map_err(|_| OperationsError::InvalidRequest)?;
    let _admission = state.scheduler.lock_settings().await;
    // Under admission no task is reserved or starts uploading until the commit,
    // which saves the paused scheduler that a path change requires.
    require_tasks_off_old_roots(state, &request).await?;
    // All policy validation and listener binding precede the single durable write.
    match state
        .store
        .config_manager()
        .commit(config.clone(), request.version)
        .map_err(|_| OperationsError::Internal)?
    {
        CasOutcome::Conflict => {
            return Err(OperationsError::Conflict(
                "settings changed since they were read",
            ))
        }
        CasOutcome::Applied { .. } => {}
    }
    state
        .scheduler
        .apply_runtime(&update.scheduler, &update.timeouts, &update.retry)
        .map_err(|error| OperationsError::from_scheduler(&error))?;
    state
        .auth
        .reconfigure(config.auth)
        .await
        .map_err(|error| OperationsError::from_auth(&error))?;
    if let Some(handoff) = handoff {
        handoff
            .apply()
            .await
            .map_err(|_| OperationsError::CommittedDegraded)?;
    }
    current(state).map(Json)
}

async fn prepare_listener(
    current: &SettingsRecord,
    request: &SettingsUpdateRequest,
    listener_available: bool,
) -> Result<Option<PreparedListener>, OperationsError> {
    if current.server == request.server {
        return Ok(None);
    }
    if !listener_available {
        return Err(OperationsError::InvalidField(
            "server",
            "live listener reconfiguration is unavailable",
        ));
    }
    // The new listener is bound before the old one is released so a failed bind
    // leaves the Controller reachable. Moving to an overlapping host on the same
    // port (for example 127.0.0.1 to 0.0.0.0) therefore cannot be hot-applied on
    // Unix. Windows lets that wildcard bind coexist with the held address, so it
    // hot-applies there; the reverse direction is rejected on both.
    let same_port = current.server.port == request.server.port;
    PreparedListener::bind(SocketAddr::new(request.server.host, request.server.port))
        .await
        .map(Some)
        .map_err(|error| {
            if same_port && error.kind() == std::io::ErrorKind::AddrInUse {
                OperationsError::InvalidField("server", SAME_PORT_HOST_CHANGE)
            } else {
                OperationsError::InvalidField("server", "address could not be bound")
            }
        })
}

const SAME_PORT_HOST_CHANGE: &str = "the host cannot change while the current listener holds \
    this port; change the port as well, or edit controller.toml and restart the Controller";

fn current(state: &OperationsState) -> Result<SettingsResponse, OperationsError> {
    let record = state
        .store
        .config_manager()
        .settings()
        .map_err(|_| OperationsError::Internal)?;
    Ok(response(state, record))
}

fn response(state: &OperationsState, record: SettingsRecord) -> SettingsResponse {
    let configured = state.store.config_manager().config();
    let restart_required = configured.paths.data_root != state.config.paths.data_root
        || configured.paths.temp_root != state.config.paths.temp_root;
    let iroh_restart_required = configured.iroh != state.config.iroh;
    SettingsResponse {
        version: record.version,
        paths: SettingsPaths {
            data_root: configured.paths.data_root,
            cache_root: configured.paths.temp_root,
        },
        restart_required,
        server: record.server,
        secure_cookie: record.auth.secure_cookie,
        session_absolute_seconds: record.auth.session_absolute_seconds,
        session_idle_seconds: record.auth.session_idle_seconds,
        scheduler: record.scheduler,
        timeouts: record.timeouts,
        retry: record.retry,
        iroh: IrohSettingsResponse {
            relay_urls: configured.iroh.relay_urls,
            use_public_relays: configured.iroh.use_public_relays,
            restart_required: iroh_restart_required,
        },
    }
}

fn configured_paths(state: &OperationsState) -> SettingsPaths {
    let paths = state.store.config_manager().config().paths;
    SettingsPaths {
        data_root: paths.data_root,
        cache_root: paths.temp_root,
    }
}

/// The roots a request asks for, spelled as the runtime stores them.
fn requested_roots(request: &SettingsUpdateRequest) -> (std::path::PathBuf, std::path::PathBuf) {
    (
        request.paths.data_root.components().collect(),
        request.paths.cache_root.components().collect(),
    )
}

fn validate_path_transition(
    state: &OperationsState,
    request: &SettingsUpdateRequest,
) -> Result<(), OperationsError> {
    let (next_data_root, next_cache_root) = requested_roots(request);
    let changing = next_data_root != state.config.paths.data_root
        || next_cache_root != state.config.paths.temp_root;
    if !changing {
        return Ok(());
    }
    if !request.scheduler.paused {
        return Err(OperationsError::InvalidField(
            "paths",
            "pause the scheduler before changing paths",
        ));
    }
    crate::config::validate_root_transition(
        &state.config.paths.data_root,
        &state.config.paths.temp_root,
        &next_data_root,
        &next_cache_root,
    )
    .map_err(|error| match error {
        crate::config::ConfigError::InvalidRoot { field, reason, .. } => {
            OperationsError::InvalidField(field, reason)
        }
        crate::config::ConfigError::Io { .. } => {
            OperationsError::InvalidField("paths", "configured path is not accessible")
        }
        _ => OperationsError::Internal,
    })?;
    Ok(())
}

/// Refuses a path change while a task may still use the current roots.
async fn require_tasks_off_old_roots(
    state: &OperationsState,
    request: &SettingsUpdateRequest,
) -> Result<(), OperationsError> {
    let (next_data_root, next_cache_root) = requested_roots(request);
    let cache_root_changing = next_cache_root != state.config.paths.temp_root;
    if next_data_root == state.config.paths.data_root && !cache_root_changing {
        return Ok(());
    }
    // One snapshot covers both checks, so a task moving between failed and
    // active cannot slip past them.
    let keeping = state
        .store
        .tasks_keeping_local_files()
        .await
        .map_err(|_| OperationsError::Internal)?;
    if keeping.iter().any(|task| !task.status.is_terminal()) {
        return Err(OperationsError::InvalidField(
            "paths",
            "wait for active tasks to finish or cancel them before changing paths",
        ));
    }
    // After the restart, retries and discards look in the new cache root: a
    // retry would miss the files a failed task kept here, and a discard would
    // leave them behind.
    if cache_root_changing
        && keeping
            .iter()
            .any(|task| !crate::scheduler::local_files_unneeded(task))
    {
        return Err(OperationsError::InvalidField(
            "paths.cache_root",
            "retry or discard the failed tasks that can still be retried before changing \
             cache_root",
        ));
    }
    Ok(())
}
