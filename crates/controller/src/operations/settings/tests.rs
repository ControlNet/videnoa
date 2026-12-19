use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

use super::{apply, OperationsError};
use crate::auth::AuthService;
use crate::config::{listener_channel, serve_reconfigurable, ConfigBootstrap, PreparedListener};
use crate::domain::{ComputeSlots, ConcurrencyLimit, SettingsPaths, SettingsUpdateRequest};
use crate::operations::{EventHub, OperationsDependencies, OperationsState};
use crate::paths::PathCapabilities;
use crate::persistence::{Database, DatabaseOptions, Store};
use crate::recovery::RecoveryConfig;
use crate::remote::PayloadLimits;
use crate::scheduler::Scheduler;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// The roots as the Controller stored them: on Windows they are the resolved
/// spelling, not a runner's 8.3 short %TEMP% path.
fn unchanged_paths(state: &OperationsState) -> SettingsPaths {
    SettingsPaths {
        data_root: state.config.paths.data_root.clone(),
        cache_root: state.config.paths.temp_root.clone(),
    }
}

async fn assert_hot_runtime(
    workspace: &TempDir,
    store: &Store,
    auth: &AuthService,
    scheduler: &Scheduler,
    recovery_config: &RecoveryConfig,
    new_port: u16,
) -> TestResult {
    assert!(store.config_manager().settings()?.scheduler.paused);
    let legacy: (i64, i64, i64, i64, i64, String, Option<String>) = sqlx::query_as(
        "SELECT version, server_port, secure_cookie, prefetch_per_worker, poll_seconds,
         config_document, pending_config_document FROM controller_settings",
    )
    .fetch_one(store.database().pool())
    .await?;
    // Only `version` changed: it counts Controller starts, not settings.
    assert_eq!(legacy, (1, 3001, 0, 1, 5, String::new(), None));
    let projected = std::fs::read_to_string(workspace.path().join("data/controller.toml"))?;
    assert!(projected.contains(&format!("port = {new_port}")));
    assert!(auth.secure_cookie());
    assert_eq!(auth.session_absolute_seconds(), 7_200);
    assert_eq!(
        scheduler.runtime_settings().timeout_settings().poll_seconds,
        12
    );
    assert_eq!(
        recovery_config.remote_timeouts(),
        scheduler.runtime_settings().remote_timeouts()
    );
    assert_eq!(
        recovery_config.health_retry(),
        (
            std::time::Duration::from_secs(2),
            std::time::Duration::from_secs(20),
            7,
        )
    );
    assert_eq!(
        reqwest::get(format!("http://127.0.0.1:{new_port}/probe"))
            .await?
            .text()
            .await?,
        "ready"
    );
    Ok(())
}

#[tokio::test]
async fn settings_update_persists_toml_and_hot_applies_every_public_field() -> TestResult {
    // Given: a fully bootstrapped runtime and an authenticated-settings state coordinator.
    let workspace = TempDir::new()?;
    let bootstrap = ConfigBootstrap::open(workspace.path())?;
    let database = Database::open(DatabaseOptions::new(
        workspace.path().join("data/controller.sqlite3"),
    ))
    .await?;
    let store = Store::new(database);
    let config = bootstrap.initialize(&store).await?;
    let paths = PathCapabilities::open(&config.paths)?;
    let scheduler = Scheduler::load(store.clone())?;
    let auth = AuthService::new(config.auth.clone(), store.clone())?;
    let recovery_config = RecoveryConfig::new(
        paths.clone(),
        scheduler.runtime_settings().remote_timeouts(),
        PayloadLimits::new(1024 * 1024, 64 * 1024)?,
        config.retry.initial,
        config.retry.maximum,
        config.retry.max_attempts.get(),
    )
    .with_runtime_settings(scheduler.runtime_settings().clone());
    let (listener, receiver) = listener_channel();
    let shutdown = CancellationToken::new();
    let initial =
        PreparedListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).await?;
    let server = tokio::spawn(serve_reconfigurable(
        initial,
        Router::new().route("/probe", get(|| async { "ready" })),
        receiver,
        shutdown.clone(),
    ));
    let state = OperationsState::new(OperationsDependencies {
        auth: auth.clone(),
        store: store.clone(),
        scheduler: scheduler.clone(),
        paths,
        config,
        events: EventHub::new(),
        payload_limits: PayloadLimits::new(1024 * 1024, 64 * 1024)?,
    })
    .with_configuration_listener(listener);
    let current = store.config_manager().settings()?;
    let reservation = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let new_port = reservation.local_addr()?.port();
    drop(reservation);
    let mut request = SettingsUpdateRequest {
        version: current.version,
        paths: unchanged_paths(&state),
        server: current.server,
        auth: current.auth,
        scheduler: current.scheduler,
        timeouts: current.timeouts,
        retry: current.retry,
        iroh: None,
    };
    request.server.port = new_port;
    request.auth.secure_cookie = true;
    request.auth.session_absolute_seconds = 7_200;
    request.auth.session_idle_seconds = 600;
    request.scheduler.paused = true;
    request.scheduler.default_compute_slots = ComputeSlots::try_from(2)?;
    request.scheduler.prefetch_per_worker = 3;
    request.scheduler.max_concurrent_uploads = ConcurrencyLimit::try_from(4)?;
    request.scheduler.max_concurrent_downloads = ConcurrencyLimit::try_from(5)?;
    request.timeouts.health_seconds = 11;
    request.timeouts.poll_seconds = 12;
    request.timeouts.transfer_seconds = 13;
    request.retry.initial_seconds = 2;
    request.retry.maximum_seconds = 20;
    request.retry.max_attempts = 7;

    // When: Web Settings applies the complete versioned request.
    let response = apply(&state, request)
        .await
        .map_err(|error| std::io::Error::other(format!("settings update failed: {error:?}")))?
        .0;

    // Then: TOML, auth, scheduler, and the live listener converge before success.
    assert_eq!(response.server.port, new_port);
    assert!(response.secure_cookie);
    assert_eq!(response.scheduler.prefetch_per_worker, 3);
    assert_eq!(response.timeouts.poll_seconds, 12);
    assert_eq!(response.retry.max_attempts, 7);
    assert_hot_runtime(
        &workspace,
        &store,
        &auth,
        &scheduler,
        &recovery_config,
        new_port,
    )
    .await?;
    shutdown.cancel();
    server.await??;
    Ok(())
}

#[tokio::test]
async fn path_change_is_staged_for_restart_after_scheduler_is_drained() -> TestResult {
    // Given: an idle Controller with its scheduler paused.
    let workspace = TempDir::new()?;
    let bootstrap = ConfigBootstrap::open(workspace.path())?;
    let database = Database::open(DatabaseOptions::new(
        workspace.path().join("data/controller.sqlite3"),
    ))
    .await?;
    let store = Store::new(database);
    let config = bootstrap.initialize(&store).await?;
    let active_paths = config.paths.clone();
    let paths = PathCapabilities::open(&active_paths)?;
    let scheduler = Scheduler::load(store.clone())?;
    let auth = AuthService::new(config.auth.clone(), store.clone())?;
    let state = OperationsState::new(OperationsDependencies {
        auth,
        store: store.clone(),
        scheduler,
        paths,
        config,
        events: EventHub::new(),
        payload_limits: PayloadLimits::new(1024 * 1024, 64 * 1024)?,
    });
    let current = store.config_manager().settings()?;
    let root = crate::paths::normalize_resolved(bootstrap.workspace().to_path_buf());
    let moved_data = root.join("moved-data");
    let moved_cache = root.join("media").join(".videnoa-cache");
    let request = SettingsUpdateRequest {
        version: current.version,
        paths: SettingsPaths {
            data_root: moved_data.clone(),
            cache_root: moved_cache.clone(),
        },
        server: current.server,
        auth: current.auth,
        scheduler: crate::domain::SchedulerStatus {
            paused: true,
            ..current.scheduler
        },
        timeouts: current.timeouts,
        retry: current.retry,
        iroh: None,
    };

    // When: the operator saves the new roots.
    let response = apply(&state, request)
        .await
        .map_err(|error| std::io::Error::other(format!("settings update failed: {error:?}")))?
        .0;

    // Then: the desired roots are durable while open runtime capabilities stay unchanged.
    assert_eq!(response.paths.data_root, moved_data);
    assert_eq!(response.paths.cache_root, moved_cache);
    assert!(response.restart_required);
    assert_eq!(state.config.paths, active_paths);
    let document = std::fs::read_to_string(bootstrap.config_file())?;
    assert!(document.contains(&format!(
        "data_root = {}",
        toml::Value::String(moved_data.display().to_string())
    )));
    assert!(document.contains(&format!(
        "cache_root = {}",
        toml::Value::String(moved_cache.display().to_string())
    )));
    Ok(())
}

#[tokio::test]
async fn path_change_requires_paused_scheduler() -> TestResult {
    // Given: an idle Controller whose scheduler is still running.
    let workspace = TempDir::new()?;
    let bootstrap = ConfigBootstrap::open(workspace.path())?;
    let database = Database::open(DatabaseOptions::new(
        workspace.path().join("data/controller.sqlite3"),
    ))
    .await?;
    let store = Store::new(database);
    let config = bootstrap.initialize(&store).await?;
    let paths = PathCapabilities::open(&config.paths)?;
    let scheduler = Scheduler::load(store.clone())?;
    let auth = AuthService::new(config.auth.clone(), store.clone())?;
    let state = OperationsState::new(OperationsDependencies {
        auth,
        store: store.clone(),
        scheduler,
        paths,
        config,
        events: EventHub::new(),
        payload_limits: PayloadLimits::new(1024 * 1024, 64 * 1024)?,
    });
    let current = store.config_manager().settings()?;
    let request = SettingsUpdateRequest {
        version: current.version,
        paths: SettingsPaths {
            data_root: workspace.path().join("moved-data"),
            cache_root: workspace.path().join("moved-cache"),
        },
        server: current.server,
        auth: current.auth,
        scheduler: current.scheduler,
        timeouts: current.timeouts,
        retry: current.retry,
        iroh: None,
    };

    // When: the running scheduler receives a path change.
    let result = apply(&state, request).await;

    // Then: no configuration is committed until the scheduler is paused.
    assert!(matches!(
        result,
        Err(OperationsError::InvalidField("paths", _))
    ));
    assert_eq!(store.config_manager().settings()?.version, current.version);
    Ok(())
}

#[tokio::test]
async fn toml_failure_changes_neither_runtime_nor_generation() -> TestResult {
    // Given: a runtime whose temporary TOML path is blocked after initialization.
    let workspace = TempDir::new()?;
    let bootstrap = ConfigBootstrap::open(workspace.path())?;
    let database = Database::open(DatabaseOptions::new(
        workspace.path().join("data/controller.sqlite3"),
    ))
    .await?;
    let store = Store::new(database);
    let config = bootstrap.initialize(&store).await?;
    let paths = PathCapabilities::open(&config.paths)?;
    let scheduler = Scheduler::load(store.clone())?;
    let auth = AuthService::new(config.auth.clone(), store.clone())?;
    let state = OperationsState::new(OperationsDependencies {
        auth: auth.clone(),
        store: store.clone(),
        scheduler: scheduler.clone(),
        paths,
        config,
        events: EventHub::new(),
        payload_limits: PayloadLimits::new(1024 * 1024, 64 * 1024)?,
    });
    let current = store.config_manager().settings()?;
    let mut request = SettingsUpdateRequest {
        version: current.version,
        paths: unchanged_paths(&state),
        server: current.server,
        auth: current.auth,
        scheduler: current.scheduler,
        timeouts: current.timeouts,
        retry: current.retry,
        iroh: None,
    };
    request.auth.secure_cookie = true;
    request.timeouts.poll_seconds = 12;
    std::fs::create_dir(workspace.path().join("data/.controller.toml.pending"))?;

    // When: atomic TOML persistence is blocked.
    let before = store.config_manager().config();
    let document = std::fs::read_to_string(bootstrap.config_file())?;
    let result = apply(&state, request).await;

    // Then: no runtime policy, generation, or saved document changes.
    assert!(matches!(result, Err(OperationsError::Internal)));
    assert!(!auth.secure_cookie());
    assert_eq!(
        scheduler.runtime_settings().timeout_settings().poll_seconds,
        5
    );
    assert_eq!(store.config_manager().config(), before);
    assert_eq!(store.config_manager().settings()?.version, current.version);
    assert_eq!(std::fs::read_to_string(bootstrap.config_file())?, document);

    Ok(())
}

#[tokio::test]
async fn server_change_without_listener_capability_is_rejected_before_commit() -> TestResult {
    // Given: an operations fixture without the production listener capability.
    let workspace = TempDir::new()?;
    let bootstrap = ConfigBootstrap::open(workspace.path())?;
    let database = Database::open(DatabaseOptions::new(
        workspace.path().join("data/controller.sqlite3"),
    ))
    .await?;
    let store = Store::new(database);
    let config = bootstrap.initialize(&store).await?;
    let paths = PathCapabilities::open(&config.paths)?;
    let scheduler = Scheduler::load(store.clone())?;
    let auth = AuthService::new(config.auth.clone(), store.clone())?;
    let state = OperationsState::new(OperationsDependencies {
        auth,
        store: store.clone(),
        scheduler,
        paths,
        config,
        events: EventHub::new(),
        payload_limits: PayloadLimits::new(1024 * 1024, 64 * 1024)?,
    });
    let current = store.config_manager().settings()?;
    let current_server = current.server.clone();
    let reservation = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let mut request = SettingsUpdateRequest {
        version: current.version,
        paths: unchanged_paths(&state),
        server: current.server,
        auth: current.auth,
        scheduler: current.scheduler,
        timeouts: current.timeouts,
        retry: current.retry,
        iroh: None,
    };
    request.server.port = reservation.local_addr()?.port();
    drop(reservation);

    // When: the fixture requests a listener address change.
    let result = apply(&state, request).await;

    // Then: capability validation fails before durable settings change.
    assert!(matches!(
        result,
        Err(OperationsError::InvalidField("server", _))
    ));
    let unchanged = store.config_manager().settings()?;
    assert_eq!(unchanged.version, current.version);
    assert_eq!(unchanged.server, current_server);
    Ok(())
}

// Windows lets a wildcard bind share a port with a held specific address, so
// this host change hot-applies there instead of being rejected.
#[cfg(unix)]
#[tokio::test]
async fn host_only_change_on_held_port_is_rejected_with_restart_guidance() -> TestResult {
    // Given: settings whose live listener holds 127.0.0.1:P and a live listener capability.
    let live = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = live.local_addr()?.port();
    let workspace = TempDir::new()?;
    let bootstrap = ConfigBootstrap::open(workspace.path())?;
    let database = Database::open(DatabaseOptions::new(
        workspace.path().join("data/controller.sqlite3"),
    ))
    .await?;
    let store = Store::new(database);
    let server_override = crate::config::ServerOverride {
        host: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
        port: std::num::NonZeroU16::new(port),
    };
    let config = bootstrap
        .initialize_with_server_override(&store, &server_override)
        .await?;
    let paths = PathCapabilities::open(&config.paths)?;
    let scheduler = Scheduler::load(store.clone())?;
    let auth = AuthService::new(config.auth.clone(), store.clone())?;
    let (listener, _receiver) = listener_channel();
    let state = OperationsState::new(OperationsDependencies {
        auth,
        store: store.clone(),
        scheduler,
        paths,
        config,
        events: EventHub::new(),
        payload_limits: PayloadLimits::new(1024 * 1024, 64 * 1024)?,
    })
    .with_configuration_listener(listener);
    let current = store.config_manager().settings()?;
    assert_eq!(current.server.port, port);
    let current_server = current.server.clone();
    let mut request = SettingsUpdateRequest {
        version: current.version,
        paths: unchanged_paths(&state),
        server: current.server,
        auth: current.auth,
        scheduler: current.scheduler,
        timeouts: current.timeouts,
        retry: current.retry,
        iroh: None,
    };

    // When: only the host changes to the wildcard address on the same port.
    request.server.host = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
    let result = apply(&state, request).await;

    // Then: the operator is told to change the port or restart, and nothing is committed.
    match result {
        Err(OperationsError::InvalidField("server", message)) => {
            assert!(message.contains("restart"), "{message}");
            assert!(message.contains("port"), "{message}");
        }
        other => panic!("unexpected result: {:?}", other.map(|_| ())),
    }
    let unchanged = store.config_manager().settings()?;
    assert_eq!(unchanged.version, current.version);
    assert_eq!(unchanged.server, current_server);
    drop(live);
    Ok(())
}

#[tokio::test]
async fn session_lifetime_beyond_bound_is_rejected_before_commit() -> TestResult {
    // Given: an idle Controller with a saved configuration document.
    let workspace = TempDir::new()?;
    let bootstrap = ConfigBootstrap::open(workspace.path())?;
    let database = Database::open(DatabaseOptions::new(
        workspace.path().join("data/controller.sqlite3"),
    ))
    .await?;
    let store = Store::new(database);
    let config = bootstrap.initialize(&store).await?;
    let paths = PathCapabilities::open(&config.paths)?;
    let scheduler = Scheduler::load(store.clone())?;
    let auth = AuthService::new(config.auth.clone(), store.clone())?;
    let state = OperationsState::new(OperationsDependencies {
        auth,
        store: store.clone(),
        scheduler,
        paths,
        config,
        events: EventHub::new(),
        payload_limits: PayloadLimits::new(1024 * 1024, 64 * 1024)?,
    });
    let document = std::fs::read_to_string(bootstrap.config_file())?;

    // Past chrono's date range, and past its TimeDelta range.
    for absolute in [10_000_000_000_000, i64::MAX.unsigned_abs()] {
        let current = store.config_manager().settings()?;
        let mut request = SettingsUpdateRequest {
            version: current.version,
            paths: SettingsPaths {
                data_root: workspace.path().join("data"),
                cache_root: workspace.path().join("data"),
            },
            server: current.server,
            auth: current.auth,
            scheduler: current.scheduler,
            timeouts: current.timeouts,
            retry: current.retry,
            iroh: None,
        };
        request.auth.session_absolute_seconds = absolute;

        // When: the lifetime cannot be represented as a session deadline.
        let result = super::update(State(state.clone()), Ok(Json(request))).await;

        // Then: it is a field error and nothing is written.
        assert!(
            matches!(
                result,
                Err(OperationsError::InvalidField("session_absolute_seconds", _))
            ),
            "{absolute}"
        );
        assert_eq!(store.config_manager().settings()?.version, current.version);
        assert_eq!(std::fs::read_to_string(bootstrap.config_file())?, document);
    }
    Ok(())
}

#[tokio::test]
async fn startup_valid_long_timeouts_and_many_attempts_can_be_saved() -> TestResult {
    // Given: an idle Controller.
    let (_workspace, _bootstrap, state) = idle_settings_fixture().await?;
    let current = state.store.config_manager().settings()?;
    let mut request = SettingsUpdateRequest {
        version: current.version,
        paths: unchanged_paths(&state),
        server: current.server,
        auth: current.auth,
        scheduler: current.scheduler,
        timeouts: current.timeouts,
        retry: current.retry,
        iroh: None,
    };
    // Values a hand-edited controller.toml may hold and startup accepts.
    request.timeouts.transfer_seconds = 30 * 24 * 60 * 60;
    request.retry.maximum_seconds = 30 * 24 * 60 * 60;
    request.retry.max_attempts = 1_000;

    // When: the Settings page saves them unchanged.
    let result = super::update(State(state.clone()), Ok(Json(request))).await;

    // Then: the update is accepted.
    assert!(result.is_ok(), "{:?}", result.err());
    let saved = state.store.config_manager().settings()?;
    assert_eq!(saved.timeouts.transfer_seconds, 30 * 24 * 60 * 60);
    assert_eq!(saved.retry.max_attempts, 1_000);
    Ok(())
}

async fn idle_settings_fixture() -> TestResult<(TempDir, ConfigBootstrap, OperationsState)> {
    let workspace = TempDir::new()?;
    let bootstrap = ConfigBootstrap::open(workspace.path())?;
    let database = Database::open(DatabaseOptions::new(
        bootstrap
            .config()
            .paths
            .data_root
            .join("controller.sqlite3"),
    ))
    .await?;
    let store = Store::new(database);
    let config = bootstrap.initialize(&store).await?;
    let paths = PathCapabilities::open(&config.paths)?;
    let scheduler = Scheduler::load(store.clone())?;
    let auth = AuthService::new(config.auth.clone(), store.clone())?;
    let state = OperationsState::new(OperationsDependencies {
        auth,
        store,
        scheduler,
        paths,
        config,
        events: EventHub::new(),
        payload_limits: PayloadLimits::new(1024 * 1024, 64 * 1024)?,
    });
    Ok((workspace, bootstrap, state))
}

fn paused_path_request(
    state: &OperationsState,
    paths: SettingsPaths,
) -> TestResult<SettingsUpdateRequest> {
    let current = state.store.config_manager().settings()?;
    Ok(SettingsUpdateRequest {
        version: current.version,
        paths,
        server: current.server,
        auth: current.auth,
        scheduler: crate::domain::SchedulerStatus {
            paused: true,
            ..current.scheduler
        },
        timeouts: current.timeouts,
        retry: current.retry,
        iroh: None,
    })
}

#[tokio::test]
async fn path_change_rejects_destinations_startup_would_reject() -> TestResult {
    // Given: an idle Controller with a paused scheduler and invalid root destinations.
    let (_workspace, bootstrap, state) = idle_settings_fixture().await?;
    let root = crate::paths::normalize_resolved(bootstrap.workspace().to_path_buf());
    let nonempty_data = root.join("nonempty-data");
    std::fs::create_dir(&nonempty_data)?;
    std::fs::write(nonempty_data.join("keep.txt"), "occupied")?;
    let nonempty_cache = root.join("nonempty-cache");
    std::fs::create_dir(&nonempty_cache)?;
    std::fs::write(nonempty_cache.join("movie.mkv"), "occupied")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&nonempty_data, std::fs::Permissions::from_mode(0o755))?;
        std::fs::set_permissions(&nonempty_cache, std::fs::Permissions::from_mode(0o755))?;
    }
    let regular_file = root.join("not-a-dir");
    std::fs::write(&regular_file, "file")?;
    let active_data = state.config.paths.data_root.clone();
    let active_cache = state.config.paths.temp_root.clone();
    let cases = vec![
        (
            "paths.data_root",
            nonempty_data.clone(),
            active_cache.clone(),
        ),
        (
            "paths.data_root",
            active_data.join("nested"),
            active_cache.clone(),
        ),
        ("paths.data_root", root.clone(), active_cache.clone()),
        (
            "paths.data_root",
            regular_file.clone(),
            active_cache.clone(),
        ),
        (
            "paths.cache_root",
            active_data.clone(),
            nonempty_cache.clone(),
        ),
        (
            "paths.cache_root",
            root.join("new-parent/data"),
            root.join("new-parent"),
        ),
        ("paths.cache_root", active_data.clone(), regular_file),
    ];
    #[cfg(unix)]
    let symlink_cases = {
        let real = root.join("real");
        std::fs::create_dir(&real)?;
        let link = root.join("link");
        std::os::unix::fs::symlink(&real, &link)?;
        vec![
            ("paths.data_root", link.join("data"), active_cache),
            ("paths.cache_root", active_data, link.join("cache")),
        ]
    };
    #[cfg(not(unix))]
    let symlink_cases = Vec::new();

    // When / Then: every destination startup would reject fails settings apply before commit.
    let document = std::fs::read_to_string(bootstrap.config_file())?;
    let initial_version = state.store.config_manager().settings()?.version;
    for (expected_field, data_root, cache_root) in cases.into_iter().chain(symlink_cases) {
        let candidate = SettingsPaths {
            data_root,
            cache_root,
        };
        let result = apply(&state, paused_path_request(&state, candidate.clone())?).await;
        assert!(
            matches!(result, Err(OperationsError::InvalidField(field, _)) if field == expected_field),
            "expected InvalidField({expected_field}) for {candidate:?}, got {:?}",
            result.map(|_| ())
        );
        assert_eq!(
            state.store.config_manager().settings()?.version,
            initial_version
        );
        assert_eq!(std::fs::read_to_string(bootstrap.config_file())?, document);
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&nonempty_data)?.permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            std::fs::metadata(&nonempty_cache)?.permissions().mode() & 0o777,
            0o755
        );
    }
    Ok(())
}

#[tokio::test]
async fn path_change_accepts_empty_destinations_and_restarts_cleanly() -> TestResult {
    // Given: an idle Controller and empty existing destinations.
    let (workspace, bootstrap, state) = idle_settings_fixture().await?;
    let root = crate::paths::normalize_resolved(bootstrap.workspace().to_path_buf());
    let moved_data = root.join("moved-data");
    let moved_cache = root.join("moved-cache");
    std::fs::create_dir(&moved_data)?;
    std::fs::create_dir(&moved_cache)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&moved_data, std::fs::Permissions::from_mode(0o755))?;
        std::fs::set_permissions(&moved_cache, std::fs::Permissions::from_mode(0o755))?;
    }
    let request = paused_path_request(
        &state,
        SettingsPaths {
            data_root: moved_data.clone(),
            cache_root: moved_cache.clone(),
        },
    )?;

    // When: settings apply stages the move, then the Controller restarts twice.
    let _ = apply(&state, request)
        .await
        .map_err(|error| std::io::Error::other(format!("settings update failed: {error:?}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&moved_data)?.permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            std::fs::metadata(&moved_cache)?.permissions().mode() & 0o777,
            0o755
        );
    }
    let restarted = ConfigBootstrap::open(workspace.path())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&moved_data)?.permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&moved_cache)?.permissions().mode() & 0o777,
            0o700
        );
    }
    // Simulate a task workspace left behind in the dedicated cache root across restarts.
    std::fs::create_dir(moved_cache.join(crate::domain::TaskId::random().to_string()))?;
    let second_restart = ConfigBootstrap::open(workspace.path())?;

    // Then: both restarts succeed with the moved roots active.
    assert_eq!(
        crate::paths::normalize_resolved(restarted.config().paths.data_root.clone()),
        moved_data
    );
    assert_eq!(
        crate::paths::normalize_resolved(second_restart.config().paths.temp_root.clone()),
        moved_cache
    );
    Ok(())
}

#[tokio::test]
async fn data_root_only_change_keeps_prior_data_root_as_cache_root() -> TestResult {
    // Given: a default installation where data_root and cache_root share workspace/data.
    let (workspace, bootstrap, state) = idle_settings_fixture().await?;
    let root = crate::paths::normalize_resolved(bootstrap.workspace().to_path_buf());
    let moved_data = root.join("moved-data");
    let request = paused_path_request(
        &state,
        SettingsPaths {
            data_root: moved_data.clone(),
            cache_root: state.config.paths.temp_root.clone(),
        },
    )?;

    // When: only data_root changes and the Controller restarts.
    let _ = apply(&state, request)
        .await
        .map_err(|error| std::io::Error::other(format!("settings update failed: {error:?}")))?;
    let restarted = ConfigBootstrap::open(workspace.path())?;

    // Then: migration succeeds and the prior data_root remains usable as cache_root.
    assert_eq!(
        crate::paths::normalize_resolved(restarted.config().paths.data_root.clone()),
        moved_data
    );
    assert_eq!(
        crate::paths::normalize_resolved(restarted.config().paths.temp_root.clone()),
        crate::paths::normalize_resolved(state.config.paths.temp_root.clone())
    );
    Ok(())
}
