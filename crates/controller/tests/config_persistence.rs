use std::fs;
use std::path::Path;

use chrono::Utc;
use tempfile::TempDir;
use videnoa_controller::config::{ConfigBootstrap, SettingsUpdate};
use videnoa_controller::persistence::{CasOutcome, Database, DatabaseOptions, Store};
use videnoa_controller::scheduler::Scheduler;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

async fn store(workspace: &TempDir) -> TestResult<Store> {
    Ok(Store::new(
        Database::open(DatabaseOptions::new(
            workspace.path().join("data/controller.sqlite3"),
        ))
        .await?,
    ))
}

#[tokio::test]
async fn toml_is_authority_even_when_legacy_sqlite_disagrees() -> TestResult {
    let workspace = TempDir::new()?;
    let bootstrap = ConfigBootstrap::open(workspace.path())?;
    let store = store(&workspace).await?;
    sqlx::query(
        "UPDATE controller_settings SET paused = 1, prefetch_per_worker = 99,
        server_port = 43210, configuration_initialized = 1, config_document = '[invalid',
        pending_config_document = '[invalid'",
    )
    .execute(store.database().pool())
    .await?;
    bootstrap.initialize(&store).await?;
    assert_eq!(store.config_manager().config(), *bootstrap.config());
    assert!(!store.config_manager().scheduler().paused);
    let scheduler = Scheduler::load(store.clone())?;
    assert!(
        scheduler
            .allows(videnoa_controller::lifecycle::DurableAction::Submit)
            .await?
    );
    let legacy: i64 = sqlx::query_scalar("SELECT prefetch_per_worker FROM controller_settings")
        .fetch_one(store.database().pool())
        .await?;
    assert_eq!(legacy, 99);
    Ok(())
}

#[tokio::test]
async fn manual_edit_is_inert_until_restart_then_loads_directly() -> TestResult {
    let workspace = TempDir::new()?;
    let bootstrap = ConfigBootstrap::open(workspace.path())?;
    let running = store(&workspace).await?;
    bootstrap.initialize(&running).await?;
    fs::write(
        bootstrap.config_file(),
        bootstrap.source().replace("port = 3001", "port = 32123"),
    )?;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(running.config_manager().config().server.port, 3001);
    let restarted = store(&workspace).await?;
    ConfigBootstrap::open(workspace.path())?
        .initialize(&restarted)
        .await?;
    assert_eq!(restarted.config_manager().config().server.port, 32123);
    Ok(())
}

#[tokio::test]
async fn pause_persists_only_in_toml_and_stale_generation_conflicts() -> TestResult {
    let workspace = TempDir::new()?;
    let bootstrap = ConfigBootstrap::open(workspace.path())?;
    let running = store(&workspace).await?;
    bootstrap.initialize(&running).await?;
    let record = running.config_manager().settings()?;
    let mut update = SettingsUpdate {
        expected_version: record.version,
        scheduler: record.scheduler,
        timeouts: record.timeouts,
        retry: record.retry,
        updated_at: Utc::now(),
    };
    update.scheduler.paused = true;
    assert!(matches!(
        running.config_manager().update_settings(&update).await?,
        CasOutcome::Applied { .. }
    ));
    let saved = fs::read_to_string(bootstrap.config_file())?;
    assert!(saved.contains("paused = true"));
    assert_eq!(
        running.config_manager().update_settings(&update).await?,
        CasOutcome::Conflict
    );
    assert_eq!(fs::read_to_string(bootstrap.config_file())?, saved);
    let legacy: (i64, i64, String, Option<String>) = sqlx::query_as(
        "SELECT paused, configuration_initialized, config_document, pending_config_document FROM controller_settings"
    ).fetch_one(running.database().pool()).await?;
    assert_eq!(legacy, (0, 0, String::new(), None));
    let restarted = store(&workspace).await?;
    ConfigBootstrap::open(workspace.path())?
        .initialize(&restarted)
        .await?;
    assert!(restarted.config_manager().scheduler().paused);
    Ok(())
}

#[tokio::test]
async fn settings_version_after_restart_is_above_every_earlier_version() -> TestResult {
    // Given: a running Controller whose settings were saved once, as an open
    // browser tab last saw them.
    let workspace = TempDir::new()?;
    let bootstrap = ConfigBootstrap::open(workspace.path())?;
    let running = store(&workspace).await?;
    bootstrap.initialize(&running).await?;
    let first = running.config_manager().settings()?;
    let mut update = SettingsUpdate {
        expected_version: first.version,
        scheduler: first.scheduler,
        timeouts: first.timeouts,
        retry: first.retry,
        updated_at: Utc::now(),
    };
    update.scheduler.prefetch_per_worker = 4;
    let CasOutcome::Applied { new_version: saved } =
        running.config_manager().update_settings(&update).await?
    else {
        return Err("first save was not applied".into());
    };
    running.database().pool().close().await;

    // When: the Controller restarts, twice, after its TOML was edited on disk.
    fs::write(
        bootstrap.config_file(),
        fs::read_to_string(bootstrap.config_file())?
            .replace("prefetch_per_worker = 4", "prefetch_per_worker = 7"),
    )?;
    let restarted = store(&workspace).await?;
    ConfigBootstrap::open(workspace.path())?
        .initialize(&restarted)
        .await?;
    let second = restarted.config_manager().settings()?;
    restarted.database().pool().close().await;
    let again = store(&workspace).await?;
    ConfigBootstrap::open(workspace.path())?
        .initialize(&again)
        .await?;
    let third = again.config_manager().settings()?;

    // Then: each run starts above every version an earlier run handed out,
    // within the integers a browser represents exactly, and a save based on
    // a version from before the restart is refused instead of overwriting
    // the edit.
    assert!(second.version > saved);
    assert!(third.version > second.version);
    assert!(third.version < (1 << 53));
    assert_eq!(third.scheduler.prefetch_per_worker, 7);
    for stale in [first.version, saved, second.version] {
        update.expected_version = stale;
        assert_eq!(
            again.config_manager().update_settings(&update).await?,
            CasOutcome::Conflict
        );
    }
    assert!(fs::read_to_string(bootstrap.config_file())?.contains("prefetch_per_worker = 7"));
    Ok(())
}

#[tokio::test]
async fn crash_after_toml_write_requires_no_database_repair() -> TestResult {
    let workspace = TempDir::new()?;
    let bootstrap = ConfigBootstrap::open(workspace.path())?;
    let running = store(&workspace).await?;
    bootstrap.initialize(&running).await?;
    let mut changed = bootstrap.config().clone();
    changed.scheduler.prefetch_per_worker = 9;
    // Simulate interruption after the durable rename, before any runtime application.
    bootstrap.persist(&changed.to_toml()?)?;
    assert_eq!(running.config_manager().scheduler().prefetch_per_worker, 1);
    let restarted = store(&workspace).await?;
    ConfigBootstrap::open(workspace.path())?
        .initialize(&restarted)
        .await?;
    assert_eq!(
        restarted.config_manager().scheduler().prefetch_per_worker,
        9
    );
    Ok(())
}

#[tokio::test]
async fn graceful_shutdown_preserves_manual_toml_edits_for_restart() -> TestResult {
    let workspace = TempDir::new()?;
    let bootstrap = ConfigBootstrap::open(workspace.path())?;
    let running = store(&workspace).await?;
    bootstrap.initialize(&running).await?;
    let scheduler = Scheduler::load(running.clone())?;
    let edited = bootstrap.source().replace("port = 3001", "port = 32127");
    fs::write(bootstrap.config_file(), &edited)?;
    videnoa_controller::recovery::ShutdownCoordinator::new()
        .shutdown(&scheduler, Utc::now(), std::time::Duration::from_secs(1))
        .await?;
    assert!(running.config_manager().scheduler().paused);
    assert_eq!(fs::read_to_string(bootstrap.config_file())?, edited);
    let restarted = store(&workspace).await?;
    ConfigBootstrap::open(workspace.path())?
        .initialize(&restarted)
        .await?;
    assert_eq!(restarted.config_manager().config().server.port, 32127);
    assert!(!restarted.config_manager().scheduler().paused);
    Ok(())
}

#[test]
fn restart_migrates_data_root_once_and_recovers_without_ephemeral_state() -> TestResult {
    // Given: an initialized Controller with durable state and newly configured roots.
    let workspace = TempDir::new()?;
    let bootstrap = ConfigBootstrap::open(workspace.path())?;
    let original_root = workspace.path().join("data");
    let moved_root = workspace.path().join("moved-data");
    let cache_root = workspace.path().join("media/.videnoa-cache");
    fs::write(original_root.join("durable-state"), "before migration")?;
    let mut changed = bootstrap.config().clone();
    changed.paths.data_root.clone_from(&moved_root);
    changed.paths.temp_root.clone_from(&cache_root);
    bootstrap.persist(&changed.to_toml()?)?;

    // When: startup applies the pending root change.
    let migrated = ConfigBootstrap::open(workspace.path())?;

    // Then: configuration and durable state live under DATA ROOT, and CACHE ROOT is ready.
    assert_eq!(migrated.config_file(), moved_root.join("controller.toml"));
    assert_eq!(migrated.config().paths.data_root, moved_root);
    assert_eq!(migrated.config().paths.temp_root, cache_root);
    assert!(migrated.retained_private_roots().contains(&original_root));
    assert_eq!(
        fs::read_to_string(moved_root.join("durable-state"))?,
        "before migration"
    );
    assert!(cache_root.is_dir());

    // When: the bootstrap locator is lost with an ephemeral container layer.
    fs::write(moved_root.join("durable-state"), "after migration")?;
    let current_config = fs::read_to_string(moved_root.join("controller.toml"))?;
    fs::write(
        moved_root.join("controller.toml"),
        current_config.replace("port = 3001", "port = 32123"),
    )?;
    fs::remove_file(original_root.join(".videnoa-data-root.toml"))?;
    let recovered = ConfigBootstrap::open(workspace.path())?;

    // Then: the activated destination is rediscovered without overwriting newer state.
    assert_eq!(recovered.config_file(), moved_root.join("controller.toml"));
    assert_eq!(recovered.config().server.port, 32123);
    assert!(recovered.retained_private_roots().contains(&original_root));
    assert_eq!(
        fs::read_to_string(moved_root.join("durable-state"))?,
        "after migration"
    );

    // When: DATA ROOT is moved again.
    let second_root = workspace.path().join("second-data");
    let mut second_config = recovered.config().clone();
    second_config.paths.data_root.clone_from(&second_root);
    recovered.persist(&second_config.to_toml()?)?;
    let moved_again = ConfigBootstrap::open(workspace.path())?;

    // Then: every retained root remains classified as private Controller storage.
    assert_eq!(
        moved_again.config_file(),
        second_root.join("controller.toml")
    );
    assert!(moved_again
        .retained_private_roots()
        .contains(&original_root));
    assert!(moved_again.retained_private_roots().contains(&moved_root));
    assert_eq!(
        fs::read_to_string(second_root.join("durable-state"))?,
        "after migration"
    );
    Ok(())
}

#[test]
fn restart_rejects_a_data_root_nested_inside_the_active_root() -> TestResult {
    // Given: a configured destination nested inside the directory being copied.
    let workspace = TempDir::new()?;
    let bootstrap = ConfigBootstrap::open(workspace.path())?;
    let mut changed = bootstrap.config().clone();
    changed.paths.data_root = workspace.path().join("data/nested");
    bootstrap.persist(&changed.to_toml()?)?;

    // When: startup tries to activate the nested destination.
    let result = ConfigBootstrap::open(workspace.path());

    // Then: migration stops before recursive self-copy can begin.
    assert!(matches!(
        result,
        Err(videnoa_controller::config::ConfigError::InvalidRoot {
            field: "paths.data_root",
            ..
        })
    ));
    assert!(!workspace.path().join("data/nested").exists());
    Ok(())
}

#[test]
fn restart_rejects_nonempty_data_root_without_changing_permissions() -> TestResult {
    // Given: an existing non-empty directory outside the active data root.
    let workspace = TempDir::new()?;
    let bootstrap = ConfigBootstrap::open(workspace.path())?;
    let destination = bootstrap.workspace().join("existing-data");
    fs::create_dir(&destination)?;
    fs::write(destination.join("keep.txt"), "user data")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&destination, fs::Permissions::from_mode(0o755))?;
    }
    let mut changed = bootstrap.config().clone();
    changed.paths.data_root.clone_from(&destination);
    bootstrap.persist(&changed.to_toml()?)?;

    // When: startup rejects the non-empty migration destination.
    let result = ConfigBootstrap::open(workspace.path());

    // Then: startup fails and the existing directory keeps its permissions.
    assert!(matches!(
        result,
        Err(videnoa_controller::config::ConfigError::InvalidRoot {
            field: "paths.data_root",
            ..
        })
    ));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&destination)?.permissions().mode() & 0o777,
            0o755
        );
    }
    Ok(())
}

/// An install from before cache root markers keeps task workspaces in its own
/// cache root; restarting, with or without a data root move, must still work.
#[test]
fn restart_keeps_existing_nonempty_cache_root_without_marker() -> TestResult {
    // Given: a separate cache root that already holds a task workspace.
    let workspace = TempDir::new()?;
    let bootstrap = ConfigBootstrap::open(workspace.path())?;
    let cache_root = bootstrap.workspace().join("cache");
    fs::create_dir_all(cache_root.join("task-1"))?;
    fs::write(cache_root.join("task-1/part.mkv"), "partial")?;
    let mut changed = bootstrap.config().clone();
    changed.paths.temp_root.clone_from(&cache_root);
    bootstrap.persist(&changed.to_toml()?)?;

    // When/Then: a plain restart accepts it.
    let restarted = ConfigBootstrap::open(workspace.path())?;
    assert_eq!(restarted.config().paths.temp_root, cache_root);

    // When/Then: a restart that moves only the data root accepts it too.
    let mut moved = restarted.config().clone();
    moved.paths.data_root = restarted.workspace().join("data-next");
    restarted.persist(&moved.to_toml()?)?;
    let migrated = ConfigBootstrap::open(workspace.path())?;
    assert_eq!(migrated.config().paths.temp_root, cache_root);
    assert!(cache_root.join("task-1/part.mkv").exists());
    Ok(())
}

#[test]
fn a_second_instance_lock_is_refused_until_the_first_is_released() -> TestResult {
    let workspace = TempDir::new()?;
    let held = ConfigBootstrap::lock_instance(workspace.path())?;

    let second = ConfigBootstrap::lock_instance(workspace.path());
    assert!(matches!(
        second,
        Err(videnoa_controller::config::ConfigError::InstanceLocked { .. })
    ));

    drop(held);
    let _reacquired = ConfigBootstrap::lock_instance(workspace.path())?;
    Ok(())
}

#[test]
fn the_instance_lock_is_not_copied_into_a_moved_data_root() -> TestResult {
    // Given: a running Controller's lock and a pending DATA ROOT move.
    let workspace = TempDir::new()?;
    let _held = ConfigBootstrap::lock_instance(workspace.path())?;
    let bootstrap = ConfigBootstrap::open(workspace.path())?;
    let moved_root = workspace.path().join("moved-data");
    let mut changed = bootstrap.config().clone();
    changed.paths.data_root.clone_from(&moved_root);
    bootstrap.persist(&changed.to_toml()?)?;

    // When: startup moves the data while the lock is held.
    let migrated = ConfigBootstrap::open(workspace.path())?;

    // Then: the data moved, and the lock stayed in the workspace data directory.
    assert_eq!(migrated.config().paths.data_root, moved_root);
    assert!(workspace.path().join("data/instance.lock").is_file());
    assert!(!moved_root.join("instance.lock").exists());
    Ok(())
}

#[test]
fn restart_refuses_a_moved_data_root_whose_volume_is_not_mounted() -> TestResult {
    // Given: a DATA ROOT moved to another directory, which is now empty, as
    // a mount point is while its volume is not mounted.
    let workspace = TempDir::new()?;
    let bootstrap = ConfigBootstrap::open(workspace.path())?;
    let moved_root = workspace.path().join("mounted-data");
    let mut changed = bootstrap.config().clone();
    changed.paths.data_root.clone_from(&moved_root);
    bootstrap.persist(&changed.to_toml()?)?;
    ConfigBootstrap::open(workspace.path())?;
    fs::remove_dir_all(&moved_root)?;
    fs::create_dir(&moved_root)?;

    // When: the Controller starts.
    let result = ConfigBootstrap::open(workspace.path());

    // Then: it refuses, and starts no fresh Controller in the empty directory.
    assert!(matches!(
        result,
        Err(videnoa_controller::config::ConfigError::InvalidRoot {
            field: "data_root_locator",
            ..
        })
    ));
    assert_eq!(fs::read_dir(&moved_root)?.count(), 0);
    Ok(())
}

/// Moves the DATA ROOT of a fresh workspace to `moved_root`.
fn move_data_root(workspace: &Path, moved_root: &Path) -> TestResult {
    let bootstrap = ConfigBootstrap::open(workspace)?;
    let mut changed = bootstrap.config().clone();
    changed.paths.data_root = moved_root.to_path_buf();
    bootstrap.persist(&changed.to_toml()?)?;
    ConfigBootstrap::open(workspace)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn an_unmounted_data_root_is_reported_before_its_mount_point_is_changed() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    // Given: a moved DATA ROOT whose volume is not mounted, leaving an empty
    // mount point with the usual 0755 mode, which only its owner may change.
    let workspace = TempDir::new()?;
    let moved_root = workspace.path().join("mounted-data");
    move_data_root(workspace.path(), &moved_root)?;
    fs::remove_dir_all(&moved_root)?;
    fs::create_dir(&moved_root)?;
    fs::set_permissions(&moved_root, fs::Permissions::from_mode(0o755))?;

    // When: the Controller starts.
    let result = ConfigBootstrap::open(workspace.path());

    // Then: it reports the missing volume without touching the mount point.
    assert!(
        matches!(
            result,
            Err(videnoa_controller::config::ConfigError::InvalidRoot {
                field: "data_root_locator",
                ..
            })
        ),
        "{result:?}"
    );
    assert_eq!(
        fs::metadata(&moved_root)?.permissions().mode() & 0o777,
        0o755
    );
    Ok(())
}

#[test]
fn restart_keeps_a_located_root_that_is_the_workspace_data_directory() -> TestResult {
    // Given: a fresh install, whose locator names the workspace data directory.
    let workspace = TempDir::new()?;
    ConfigBootstrap::open(workspace.path())?;
    assert!(workspace
        .path()
        .join("data/.videnoa-data-root.toml")
        .is_file());
    fs::remove_file(workspace.path().join("data/controller.toml"))?;

    // When/Then: a missing configuration there is recreated with defaults.
    let restarted = ConfigBootstrap::open(workspace.path())?;
    assert!(restarted.config_file().is_file());
    Ok(())
}
