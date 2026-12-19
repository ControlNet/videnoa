use std::net::{IpAddr, SocketAddr};
use std::num::NonZeroU16;
use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;
use videnoa_controller::auth::{AuthService, SESSION_PURGE_INTERVAL};
use videnoa_controller::config::{
    listener_channel, serve_reconfigurable, ConfigBootstrap, ControllerConfig, InstanceLock,
    PreparedListener, ServerOverride,
};
use videnoa_controller::operations::{EventHub, OperationsDependencies, OperationsState};
use videnoa_controller::orchestration::Orchestrator;
use videnoa_controller::paths::PathCapabilities;
use videnoa_controller::persistence::{Database, DatabaseOptions, Store};
use videnoa_controller::recovery::{Reconciler, RecoveryConfig, ShutdownCoordinator};
use videnoa_controller::remote::{PayloadLimits, RemoteTimeouts};
use videnoa_controller::scheduler::{
    Scheduler, TransferConfig, TransferExecutor, TransferResources,
};
use videnoa_controller::tasks::{HistoryRetention, TaskService, HISTORY_SWEEP_INTERVAL};
use videnoa_controller::workers::WorkerHealthService;
use videnoa_controller::{controller_app_router, FrontendAssets, StartupError};

mod termination;

use termination::{shutdown_signal, RuntimeError, RuntimeExit};

const RECOVERY_JSON_LIMIT: usize = 1024 * 1024;
const RECOVERY_TRANSFER_CHUNK: usize = 64 * 1024;
const SHUTDOWN_DRAIN_BOUND: Duration = Duration::from_secs(30);

#[derive(Debug, Parser)]
#[command(
    name = "videnoa-controller",
    version,
    about = "GPU-free Videnoa coordination service"
)]
struct Cli {
    #[arg(long)]
    host: Option<IpAddr>,
    #[arg(long)]
    port: Option<NonZeroU16>,
}

fn frontend_assets() -> Result<FrontendAssets, StartupError> {
    #[cfg(debug_assertions)]
    {
        let directory =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../controller-web/dist");
        FrontendAssets::from_dist(directory)
    }

    #[cfg(not(debug_assertions))]
    {
        FrontendAssets::embedded()
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    videnoa_controller::logging::init();
    let result = Box::pin(run_controller(cli)).await;
    if result.is_err() {
        tracing::error!("Controller stopped with an error");
    }
    result
}

async fn run_controller(cli: Cli) -> anyhow::Result<()> {
    let (instance, bootstrap) = open_workspace()?;
    let store = open_store(bootstrap.config()).await?;
    let config = load_configuration(&bootstrap, &store, &cli).await?;
    let address = SocketAddr::new(config.server.host, config.server.port);
    let paths = open_path_capabilities(&bootstrap, &config)?;
    let recovery = recovery_runtime(&config, &store, &paths)?;
    let scheduler = recovery.scheduler;
    let shutdown = recovery.shutdown;
    let payload_limits = recovery.payload_limits;
    let auth = open_auth(&config, &store).await?;
    let events = EventHub::new();
    let orchestration = Orchestrator::new(
        store.clone(),
        scheduler.clone(),
        recovery.reconciler,
        recovery.transfers,
        shutdown.clone(),
        &events,
    );
    let worker_health = WorkerHealthService::new(
        store.clone(),
        scheduler.runtime_settings().clone(),
        payload_limits,
        shutdown.clone(),
        &events,
    );
    let history = history_retention(&store, &paths, &config, &scheduler, payload_limits);
    let runtime = run_background_services(orchestration, worker_health, &auth, history, &shutdown);
    let tasks = TaskService::with_events(store.clone(), paths.clone(), events.clone());
    warn_runtime_config(&config);
    let assets = frontend_assets()?;
    let http_shutdown = shutdown.cancellation_token();
    let (listener, rebinds) = listener_channel();
    let operations = OperationsState::new(OperationsDependencies {
        auth: auth.clone(),
        store: store.clone(),
        scheduler: scheduler.clone(),
        paths: paths.clone(),
        config: config.clone(),
        events: events.clone(),
        payload_limits,
    })
    .with_configuration_listener(listener);
    let router = controller_app_router(
        &assets,
        auth.clone(),
        tasks,
        operations.with_shutdown(http_shutdown.child_token()),
    )
    .layer(axum::middleware::from_fn(
        videnoa_controller::logging::request,
    ));
    let prepared = PreparedListener::bind(address)
        .await
        .map_err(|source| StartupError::Bind { address, source })?;
    tracing::info!(%address, version = env!("CARGO_PKG_VERSION"), paused = config.scheduler.paused, transfer_timeout_seconds = config.timeouts.transfer.as_secs(), "Controller ready");
    let server = async {
        serve_reconfigurable(prepared, router, rebinds, http_shutdown.child_token())
            .await
            .map_err(StartupError::Serve)
    };
    // Boxed so that the wait for each can take it and drop it, with what it
    // holds, before the database is closed.
    let mut server = Box::pin(server);
    let mut runtime = Box::pin(runtime);
    let exit = tokio::select! {
        result = &mut server => RuntimeExit::Server(result),
        result = &mut runtime => RuntimeExit::Runtime(result),
        signal = shutdown_signal() => RuntimeExit::Signal(signal),
    };
    tracing::info!("Controller shutdown started");
    http_shutdown.cancel();
    let (deadline, shutdown_result) = drain(&shutdown, &scheduler).await;
    match exit {
        RuntimeExit::Server(primary) => {
            let runtime_result = stop_runtime(runtime, deadline).await;
            primary?;
            shutdown_result?;
            runtime_result?;
        }
        RuntimeExit::Runtime(primary) => {
            let server_result = server.await;
            primary?;
            shutdown_result?;
            server_result?;
        }
        RuntimeExit::Signal(primary) => {
            let (server_result, runtime_result) =
                tokio::join!(server, stop_runtime(runtime, deadline));
            primary?;
            shutdown_result?;
            server_result?;
            runtime_result?;
        }
    }
    videnoa_controller::remote::shutdown_iroh().await;
    close_database(&store, instance).await;
    tracing::info!("Controller shutdown completed");
    Ok(())
}

/// Drains in-flight work within [`SHUTDOWN_DRAIN_BOUND`], and returns the
/// deadline that also bounds the wait for the background services.
async fn drain(
    shutdown: &ShutdownCoordinator,
    scheduler: &Scheduler,
) -> (
    tokio::time::Instant,
    Result<videnoa_controller::recovery::DrainOutcome, videnoa_controller::recovery::ShutdownError>,
) {
    let deadline = tokio::time::Instant::now() + SHUTDOWN_DRAIN_BOUND;
    let drained = shutdown
        .shutdown(scheduler, chrono::Utc::now(), SHUTDOWN_DRAIN_BOUND)
        .await;
    (deadline, drained)
}

/// Waits for the background services to stop until the shutdown deadline;
/// past it they are dropped, so a service stuck on a Worker cannot hold the
/// process open.
async fn stop_runtime(
    runtime: impl std::future::Future<Output = Result<(), RuntimeError>>,
    deadline: tokio::time::Instant,
) -> Result<(), RuntimeError> {
    tokio::time::timeout_at(deadline, runtime)
        .await
        .unwrap_or_else(|_| {
            tracing::warn!("background services did not stop before the shutdown deadline");
            Ok(())
        })
}

/// Locks the workspace before opening its configuration, which may move the
/// data: a second Controller must not migrate or open the live database before
/// its own bind would fail. The lock is held until the database is closed.
fn open_workspace() -> anyhow::Result<(InstanceLock, ConfigBootstrap)> {
    let workspace = std::env::current_dir()?.canonicalize()?;
    let instance = ConfigBootstrap::lock_instance(&workspace)?;
    let bootstrap = ConfigBootstrap::open(&workspace)?;
    Ok((instance, bootstrap))
}

/// Opens authentication and revokes the sessions another credential or cookie
/// policy issued, such as the one before this start: turning that policy back
/// later must not revive them.
async fn open_auth(config: &ControllerConfig, store: &Store) -> anyhow::Result<AuthService> {
    let auth = AuthService::new(config.auth.clone(), store.clone())?;
    auth.revoke_sessions_outside_policy(chrono::Utc::now())
        .await?;
    Ok(auth)
}

/// Closes the database, then releases the lock that kept other Controllers out.
async fn close_database(store: &Store, instance: InstanceLock) {
    store.database().clone().close().await;
    drop(instance);
}

fn open_path_capabilities(
    bootstrap: &ConfigBootstrap,
    config: &ControllerConfig,
) -> Result<PathCapabilities, videnoa_controller::paths::PathError> {
    PathCapabilities::open_with_additional_private_roots(
        &config.paths,
        bootstrap
            .retained_private_roots()
            .iter()
            .map(PathBuf::as_path),
    )
}

async fn open_store(config: &ControllerConfig) -> anyhow::Result<Store> {
    let data_root = &config.paths.data_root;
    videnoa_controller::remote::configure_iroh(data_root, &config.iroh)?;
    let database =
        Database::open(DatabaseOptions::new(data_root.join("controller.sqlite3"))).await?;
    Ok(Store::new(database))
}

async fn load_configuration(
    bootstrap: &ConfigBootstrap,
    store: &Store,
    cli: &Cli,
) -> anyhow::Result<ControllerConfig> {
    bootstrap
        .initialize_with_server_override(
            store,
            &ServerOverride {
                host: cli.host,
                port: cli.port,
            },
        )
        .await
        .map_err(Into::into)
}

fn warn_runtime_config(config: &ControllerConfig) {
    if !config.auth.secure_cookie {
        tracing::warn!(
            "session cookies are running without Secure; use only on trusted HTTP networks"
        );
    }
    if !config.server.host.is_loopback() {
        tracing::warn!(
            "Controller is exposed beyond localhost; the first administrator setup request claims instance ownership"
        );
    }
}

fn history_retention(
    store: &Store,
    paths: &PathCapabilities,
    config: &ControllerConfig,
    scheduler: &Scheduler,
    payload_limits: PayloadLimits,
) -> HistoryRetention {
    HistoryRetention::new(
        store.clone(),
        paths.clone(),
        config.history,
        scheduler.runtime_settings().clone(),
        payload_limits,
    )
}

struct RecoveryRuntime {
    scheduler: Scheduler,
    transfers: TransferExecutor,
    reconciler: Reconciler,
    shutdown: ShutdownCoordinator,
    payload_limits: PayloadLimits,
}

fn recovery_runtime(
    config: &ControllerConfig,
    store: &Store,
    paths: &PathCapabilities,
) -> anyhow::Result<RecoveryRuntime> {
    let shutdown = ShutdownCoordinator::new();
    let remote_timeouts = RemoteTimeouts::new(
        config.timeouts.health,
        config.timeouts.poll,
        config.timeouts.transfer,
    )?;
    let payload_limits = PayloadLimits::new(RECOVERY_JSON_LIMIT, RECOVERY_TRANSFER_CHUNK)?;
    let scheduler = Scheduler::load(store.clone())?;
    let transfers = TransferExecutor::new(
        TransferResources {
            store: store.clone(),
            paths: paths.clone(),
            coordinator: scheduler.transfers().clone(),
        },
        TransferConfig {
            payload_limits,
            runtime_settings: scheduler.runtime_settings().clone(),
        },
    )
    .with_clock(std::sync::Arc::new(chrono::Utc::now));
    let reconciler = Reconciler::new(
        store.clone(),
        RecoveryConfig::new(
            paths.clone(),
            remote_timeouts,
            payload_limits,
            config.retry.initial,
            config.retry.maximum,
            config.retry.max_attempts.get(),
        )
        .with_runtime_settings(scheduler.runtime_settings().clone()),
        shutdown.clone(),
    );
    Ok(RecoveryRuntime {
        scheduler,
        transfers,
        reconciler,
        shutdown,
        payload_limits,
    })
}

async fn run_background_services(
    orchestration: Orchestrator,
    worker_health: WorkerHealthService,
    auth: &AuthService,
    history: HistoryRetention,
    shutdown: &ShutdownCoordinator,
) -> Result<(), RuntimeError> {
    let cancellation = shutdown.cancellation_token();
    let orchestration = async { orchestration.run().await.map_err(RuntimeError::from) };
    let worker_health = async { worker_health.run().await.map_err(RuntimeError::from) };
    let sessions = async {
        auth.clone()
            .run_session_maintenance(SESSION_PURGE_INTERVAL, cancellation)
            .await;
        Ok(())
    };
    let history_shutdown = shutdown.cancellation_token();
    let history = async {
        history.run(HISTORY_SWEEP_INTERVAL, history_shutdown).await;
        Ok(())
    };
    tokio::try_join!(orchestration, worker_health, sessions, history)?;
    Ok(())
}
