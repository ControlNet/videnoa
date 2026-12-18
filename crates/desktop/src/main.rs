#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::net::TcpListener;
use std::path::Path;

use tauri::{webview::WebviewWindowBuilder, Manager, RunEvent, WebviewUrl};
use tracing::{error, info, warn};
use tracing_subscriber::prelude::*;

use videnoa_core::config::{config_path, data_dir, initialize_data_dir, AppConfig};
use videnoa_core::logging::{
    compose_logging_init_plan, install_panic_hook, FileSinkPlan, LoggingInitOptions,
    PanicHookInstallPlan, RuntimeLogMode, DEFAULT_LOG_FILTER,
};
use videnoa_core::server::http_server::HttpServer;
use videnoa_core::server::{app_router_with_static, app_state_with_config, AppState};

/// How long closing the app waits for running jobs to stop.
const JOB_SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(6);
/// How long closing the app then waits for iroh to tell its peers.
const IROH_SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

fn init_logging(data_dir: std::path::PathBuf) {
    let panic_hook_plan = install_panic_hook(Some(data_dir.as_path()));
    if let PanicHookInstallPlan::Fallback {
        attempted_crash_dir,
        reason,
    } = &panic_hook_plan
    {
        eprintln!(
            "Warning: panic crash artifact hook unavailable (path: {}; reason: {}). Panics will not be persisted to crash logs.",
            attempted_crash_dir
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "<none>".to_string()),
            reason,
        );
    }

    let init_plan = compose_logging_init_plan(&LoggingInitOptions {
        mode: RuntimeLogMode::Desktop,
        data_dir: Some(data_dir),
        rust_log_env: std::env::var("RUST_LOG").ok(),
        ..Default::default()
    });

    let console_layer = tracing_subscriber::fmt::layer()
        .with_writer(videnoa_core::logging::redacting_make_writer(
            std::io::stderr,
        ))
        .with_filter(parse_env_filter_with_fallback(
            &init_plan.filters.console_filter,
            "console",
        ));
    let file_filter = init_plan.filters.file_filter;
    let file_sink = init_plan.file_sink;

    let mut fallback_warning = None;

    match file_sink {
        FileSinkPlan::Ready(ready_file_sink) => {
            let subscriber = tracing_subscriber::registry().with(console_layer).with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(videnoa_core::logging::redacting_make_writer(
                        ready_file_sink.appender,
                    ))
                    .with_filter(parse_env_filter_with_fallback(&file_filter, "file")),
            );
            tracing::subscriber::set_global_default(subscriber)
                .expect("failed to install desktop tracing subscriber");
        }
        FileSinkPlan::Fallback(fallback_file_sink) => {
            fallback_warning = Some(fallback_file_sink);
            let subscriber = tracing_subscriber::registry().with(console_layer);
            tracing::subscriber::set_global_default(subscriber)
                .expect("failed to install desktop tracing subscriber");
        }
    }

    if let Some(fallback) = fallback_warning {
        warn!(
            attempted_log_dir = ?fallback.attempted_log_dir,
            retention_files = fallback.retention_files,
            reason = %fallback.reason,
            "Desktop file sink unavailable, continuing with console-only logging"
        );
    }

    if let PanicHookInstallPlan::Fallback {
        attempted_crash_dir,
        reason,
    } = panic_hook_plan
    {
        warn!(
            attempted_crash_dir = ?attempted_crash_dir,
            reason = %reason,
            "Desktop panic crash artifact hook unavailable; continuing without panic artifacts"
        );
    }
}

fn parse_env_filter_with_fallback(filter: &str, sink_name: &str) -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::try_new(filter).unwrap_or_else(|error| {
        eprintln!(
            "Invalid {sink_name} log filter '{filter}': {error}. Falling back to '{DEFAULT_LOG_FILTER}'."
        );
        tracing_subscriber::EnvFilter::new(DEFAULT_LOG_FILTER)
    })
}

fn select_startup_window_size<R: tauri::Runtime>(app: &tauri::App<R>) -> (f64, f64) {
    let default_size = (1280.0, 720.0);

    let (monitor_width_px, monitor_height_px, scale_factor) = match app.primary_monitor() {
        Ok(Some(monitor)) => {
            let size = monitor.size();
            (
                f64::from(size.width),
                f64::from(size.height),
                monitor.scale_factor(),
            )
        }
        Ok(None) => return default_size,
        Err(err) => {
            warn!(error = %err, "Failed to read primary monitor size, using default startup window size");
            return default_size;
        }
    };

    if scale_factor <= 0.0 {
        warn!(
            scale_factor,
            "Invalid monitor scale factor, using default startup window size"
        );
        return default_size;
    }

    let (target_width_px, target_height_px) = if monitor_height_px >= 2160.0 {
        (2560.0, 1440.0)
    } else if monitor_height_px >= 1440.0 {
        (1920.0, 1080.0)
    } else {
        (1280.0, 720.0)
    };

    let monitor_width = monitor_width_px / scale_factor;
    let monitor_height = monitor_height_px / scale_factor;
    let target_width = target_width_px / scale_factor;
    let target_height = target_height_px / scale_factor;

    let scale = (monitor_width / target_width)
        .min(monitor_height / target_height)
        .min(1.0);
    let window_width = (target_width * scale).floor().max(1.0);
    let window_height = (target_height * scale).floor().max(1.0);

    info!(
        monitor_width_px,
        monitor_height_px,
        scale_factor,
        monitor_width,
        monitor_height,
        target_width_px,
        target_height_px,
        window_width,
        window_height,
        "Selected desktop startup window size"
    );

    (window_width, window_height)
}

/// The URL of the local server, which listens on IPv4 loopback only.
fn local_server_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

fn detect_startup_locale() -> String {
    sys_locale::get_locale()
        .map(|locale| videnoa_core::config::normalize_supported_locale(&locale))
        .unwrap_or_else(|| videnoa_core::config::FALLBACK_LOCALE.to_string())
}

trait FocusableWindow {
    fn unminimize_window(&self) -> tauri::Result<()>;
    fn show_window(&self) -> tauri::Result<()>;
    fn focus_window(&self) -> tauri::Result<()>;
}

impl<R: tauri::Runtime> FocusableWindow for tauri::WebviewWindow<R> {
    fn unminimize_window(&self) -> tauri::Result<()> {
        self.unminimize()
    }

    fn show_window(&self) -> tauri::Result<()> {
        self.show()
    }

    fn focus_window(&self) -> tauri::Result<()> {
        self.set_focus()
    }
}

fn focus_existing_window<W: FocusableWindow>(window: Option<&W>) {
    let Some(window) = window else {
        warn!("Second desktop launch received before main window was ready");
        return;
    };
    if let Err(err) = window.unminimize_window() {
        warn!(error = %err, "Failed to unminimize existing desktop window");
    }
    if let Err(err) = window.show_window() {
        warn!(error = %err, "Failed to show existing desktop window");
    }
    if let Err(err) = window.focus_window() {
        warn!(error = %err, "Failed to focus existing desktop window");
    }
}

fn focus_main_window<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    let window = app.get_webview_window("main");
    focus_existing_window(window.as_ref());
}

fn main() {
    // SAFETY: configure malloc before Tauri and the native inference libraries start threads.
    unsafe { videnoa_core::runtime::configure_host_memory() };
    videnoa_core::runtime::setup_runtime_libs();
    let startup_data_dir = data_dir(None);
    init_logging(startup_data_dir.clone());
    videnoa_core::runtime::log_runtime_lib_status();

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            focus_main_window(app);
        }))
        .setup(move |app| {
            let data_dir = startup_data_dir.clone();
            let cfg_path = config_path(&data_dir);
            let first_launch = !cfg_path.exists();

            if let Err(e) = initialize_data_dir(&data_dir) {
                warn!(error = %e, "Failed to initialize data directory");
            }
            let mut config = AppConfig::load_from_path(&cfg_path)?;

            if first_launch {
                let startup_locale = detect_startup_locale();
                if config.locale != startup_locale {
                    config.locale = startup_locale.clone();
                    if let Err(err) = config.save_to_path(&cfg_path) {
                        warn!(
                            error = %err,
                            locale = %startup_locale,
                            "Failed to persist first-launch locale to config"
                        );
                    } else {
                        info!(
                            locale = %startup_locale,
                            "Initialized desktop locale from system language"
                        );
                    }
                }
            }

            let state = app_state_with_config(config, cfg_path, data_dir.clone());
            state.ensure_auth_ready()?;
            state.ensure_jobs_ready()?;
            app.manage(state.clone());

            #[cfg(debug_assertions)]
            let static_path = {
                let dir = Path::new("web/dist");
                if dir.is_dir() {
                    Some(dir)
                } else {
                    info!(
                        "web/dist/ not found — serving API only (run `cd web && npm run build` first)"
                    );
                    None
                }
            };
            #[cfg(not(debug_assertions))]
            let static_path: Option<&Path> = None;

            let iroh_state = state.clone();
            let router = app_router_with_static(state, static_path);

            let listener = TcpListener::bind("127.0.0.1:0")?;
            listener.set_nonblocking(true)?;
            let port = listener.local_addr()?.port();

            tauri::async_runtime::spawn(async move {
                if let Err(error) = iroh_state.reconcile_iroh().await {
                    error!(%error, "Failed to start iroh");
                }
                let listener = match tokio::net::TcpListener::from_std(listener) {
                    Ok(listener) => listener,
                    Err(err) => {
                        error!(error = %err, "Failed to create Tokio listener");
                        return;
                    }
                };

                if let Err(err) = HttpServer::new(listener, router).serve().await {
                    error!(error = %err, "Axum server stopped");
                }
            });

            let local_server_url = local_server_url(port);
            info!(
                mode = "desktop",
                pid = std::process::id(),
                data_dir = %data_dir.display(),
                local_server_url = %local_server_url,
                local_server_port = port,
                "Desktop runtime startup metadata"
            );
            let url = url::Url::parse(&local_server_url)?;
            let (window_width, window_height) = select_startup_window_size(app);

            WebviewWindowBuilder::new(app, "main".to_string(), WebviewUrl::External(url))
                .disable_drag_drop_handler()
                .decorations(false)
                .inner_size(window_width, window_height)
                .title("Videnoa")
                .build()?;

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            if let RunEvent::Exit = event {
                if let Some(state) = app.try_state::<AppState>() {
                    stop_jobs(state.inner().clone());
                }
                // Jobs that did not stop in time must not leave FFmpeg or
                // mkvmerge running after the app exits.
                videnoa_core::subprocess::kill_active_children();
            }
        });
}

/// Asks running jobs to stop and waits briefly, so they end as cancelled
/// by the shutdown instead of disappearing with the process.
fn stop_jobs(state: AppState) {
    tauri::async_runtime::block_on(async move {
        state.begin_shutdown();
        let still_running = state.wait_for_jobs_to_stop(JOB_SHUTDOWN_GRACE).await;
        if !still_running.is_empty() {
            warn!(
                job_ids = ?still_running,
                "Jobs still running at exit; the next start marks them cancelled and removes their staged outputs"
            );
        }
        // Tell tunnel peers this worker is gone instead of leaving them a
        // connection that only times out.
        let _ = tokio::time::timeout(IROH_SHUTDOWN_GRACE, state.shutdown_iroh()).await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The WebView must reach the IPv4 listener it was given, not whatever
    /// `localhost` resolves to first (possibly `::1`, which another local
    /// user could bind).
    #[test]
    fn the_webview_opens_the_ipv4_loopback_listener() {
        assert_eq!(local_server_url(4321), "http://127.0.0.1:4321");
        let capability = include_str!("../capabilities/main-window-controls.json");
        assert!(!capability.contains("localhost"), "{capability}");
    }

    #[test]
    fn focus_existing_window_restores_shows_and_focuses_in_order() {
        use std::cell::RefCell;

        struct FakeWindow {
            calls: RefCell<Vec<&'static str>>,
            fail_unminimize: bool,
        }

        impl FocusableWindow for FakeWindow {
            fn unminimize_window(&self) -> tauri::Result<()> {
                self.calls.borrow_mut().push("unminimize");
                if self.fail_unminimize {
                    return Err(tauri::Error::WindowNotFound);
                }
                Ok(())
            }

            fn show_window(&self) -> tauri::Result<()> {
                self.calls.borrow_mut().push("show");
                Ok(())
            }

            fn focus_window(&self) -> tauri::Result<()> {
                self.calls.borrow_mut().push("focus");
                Ok(())
            }
        }

        let window = FakeWindow {
            calls: RefCell::new(Vec::new()),
            fail_unminimize: false,
        };
        focus_existing_window(Some(&window));
        assert_eq!(*window.calls.borrow(), vec!["unminimize", "show", "focus"]);

        // An error on one step does not panic or skip focusing.
        let failing = FakeWindow {
            calls: RefCell::new(Vec::new()),
            fail_unminimize: true,
        };
        focus_existing_window(Some(&failing));
        assert_eq!(*failing.calls.borrow(), vec!["unminimize", "show", "focus"]);

        // Missing window during early startup does not panic.
        focus_existing_window::<FakeWindow>(None);
    }
}
