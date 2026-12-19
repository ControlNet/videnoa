//! Worker iroh lifecycle. Configuration and password mutations share settings_lock.
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{ConnectInfo, Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Serialize;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use videnoa_transport::{Authorizer, Identity, Network, PeerMap, Server};

use super::{api_router, AppError, AppState};

/// How long stopping iroh waits for requests on the private API listener.
const API_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Marks a request that arrived through the iroh tunnel, set on every request
/// the private API listener serves.
#[derive(Clone, Copy, Debug)]
pub(super) struct ThroughIroh;

#[derive(Default)]
pub(super) struct Runtime {
    inner: Mutex<RuntimeInner>,
    pub peers: PeerMap,
}
#[derive(Default)]
struct RuntimeInner {
    identity: Option<Identity>,
    server: Option<Server>,
    /// The relays `server` was started with.
    network: Option<Network>,
    api_stop: Option<CancellationToken>,
    api_task: Option<tokio::task::JoinHandle<()>>,
    /// Where the private API listener listens.
    api_addr: Option<SocketAddr>,
    error: Option<String>,
}
impl RuntimeInner {
    async fn shutdown(&mut self) {
        if let Some(stop) = self.api_stop.take() {
            stop.cancel();
        }
        if let Some(server) = self.server.take() {
            server.shutdown().await;
        }
        self.network = None;
        self.api_addr = None;
        if let Some(task) = self.api_task.take() {
            let _ = task.await;
        }
        self.identity = None;
        self.error = None;
    }
}
impl Drop for RuntimeInner {
    fn drop(&mut self) {
        if let Some(stop) = &self.api_stop {
            stop.cancel();
        }
    }
}

#[derive(Serialize)]
pub struct IrohStatus {
    enabled: bool,
    running: bool,
    endpoint_id: Option<String>,
    error: Option<String>,
}

impl AppState {
    #[cfg(test)]
    pub(super) async fn iroh_addr(&self) -> Option<videnoa_transport::EndpointAddr> {
        self.inner
            .iroh
            .inner
            .lock()
            .await
            .server
            .as_ref()
            .map(Server::addr)
    }

    #[cfg(test)]
    pub(super) async fn iroh_relays(&self) -> Option<Vec<String>> {
        self.inner
            .iroh
            .inner
            .lock()
            .await
            .network
            .as_ref()
            .map(|network| network.relays().iter().map(ToString::to_string).collect())
    }

    #[cfg(test)]
    pub(super) async fn iroh_api_addr(&self) -> Option<SocketAddr> {
        self.inner.iroh.inner.lock().await.api_addr
    }

    pub(super) fn iroh_password_enabled(&self) -> Result<bool, AppError> {
        self.inner
            .auth
            .as_ref()
            .map_err(|_| AppError::Internal("Authentication unavailable".into()))?
            .password_enabled()
            .map_err(|_| AppError::Internal("Authentication unavailable".into()))
    }

    /// Reconciles the internal API listener and iroh endpoint with stored settings.
    /// Call while serializing settings/password changes, or before accepting requests.
    pub async fn reconcile_iroh(&self) -> anyhow::Result<()> {
        let iroh = self.inner.config.read().await.iroh.clone();
        let enabled = iroh.enabled;
        let mut runtime = self.inner.iroh.inner.lock().await;
        if !enabled {
            runtime.shutdown().await;
            return Ok(());
        }
        let network = match iroh.network() {
            Ok(network) => network,
            Err(error) => {
                runtime.error = Some(error.to_string());
                return Err(error);
            }
        };
        let auth = self
            .inner
            .auth
            .as_ref()
            .map_err(|_| anyhow::anyhow!("Authentication unavailable"))?
            .clone();
        if !auth.password_enabled()? {
            runtime.error = Some("Set a worker password before enabling iroh".into());
            anyhow::bail!("Set a worker password before enabling iroh");
        }
        if runtime.server.is_some() {
            if runtime.network.as_ref() == Some(&network) {
                return Ok(());
            }
            // Relays changed: restart the endpoint with the same identity.
            runtime.shutdown().await;
        }
        let result = async {
            if runtime.identity.is_none() {
                runtime.identity = Some(Identity::open(&self.inner.data_dir)?);
            }
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let target = listener.local_addr()?;
            let authorize: Authorizer = Arc::new(move |peer, password| {
                let auth = auth.clone();
                Box::pin(async move { auth.verify_tunnel(peer, password).await })
            });
            let identity = runtime.identity.as_ref().expect("identity was initialized");
            let server = Server::start(
                identity,
                target,
                authorize,
                self.inner.iroh.peers.clone(),
                &network,
            )
            .await?;
            let stop = CancellationToken::new();
            let stopped = stop.clone();
            let router = api_router(self.clone()).layer(axum::middleware::from_fn_with_state(
                self.clone(),
                admit_tunnel_requests,
            ));
            let task = tokio::spawn(async move {
                let _ = super::http_server::HttpServer::new(listener, router)
                    .drain_timeout(API_DRAIN_TIMEOUT)
                    .serve_with_graceful_shutdown(async move {
                        stopped.cancelled().await;
                    })
                    .await;
            });
            tracing::info!(
                endpoint_id = %server.id(),
                self_hosted_relays = network.relays().len(),
                "iroh enabled"
            );
            runtime.server = Some(server);
            runtime.network = Some(network);
            runtime.api_stop = Some(stop);
            runtime.api_task = Some(task);
            runtime.api_addr = Some(target);
            anyhow::Ok(())
        }
        .await;
        runtime.error = result.as_ref().err().map(ToString::to_string);
        result
    }

    pub async fn shutdown_iroh(&self) {
        let mut runtime = self.inner.iroh.inner.lock().await;
        runtime.shutdown().await;
    }

    pub(super) async fn disable_iroh_persisted(&self) -> Result<(), AppError> {
        // Persist the disabled flag before deleting the password, so crashes fail closed.
        let mut config = self.inner.config.write().await;
        if config.iroh.enabled {
            let mut disabled = config.clone();
            disabled.iroh.enabled = false;
            disabled.save_to_path(&self.inner.config_path)?;
            *config = disabled;
        }
        drop(config);
        self.shutdown_iroh().await;
        Ok(())
    }
}

/// Refuses a request that arrived through the iroh tunnel. Settings changes
/// and password removal can stop iroh, which would cut the tunnel carrying
/// the request before it is answered, and stopping iroh waits for that
/// request's own listener.
pub(super) fn refuse_through_iroh(
    through_iroh: Option<Extension<ThroughIroh>>,
) -> Result<(), AppError> {
    if through_iroh.is_some() {
        return Err(AppError::Forbidden(
            "change this from the worker itself, not through iroh".into(),
        ));
    }
    Ok(())
}

/// Serves on the private API listener only the connections the tunnel opened,
/// which it registers in the peer map before connecting, and marks their
/// requests [`ThroughIroh`]. Any other local process connecting to that
/// loopback port is refused before it reaches a route.
async fn admit_tunnel_requests(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0);
    if !peer.is_some_and(|peer| state.inner.iroh.peers.get(peer).is_some()) {
        return AppError::Forbidden("this listener only serves the iroh tunnel".into())
            .into_response();
    }
    request.extensions_mut().insert(ThroughIroh);
    next.run(request).await
}

pub(super) async fn status(State(state): State<AppState>) -> Result<Json<IrohStatus>, AppError> {
    let enabled = state.inner.config.read().await.iroh.enabled;
    if !enabled {
        return Ok(Json(IrohStatus {
            enabled: false,
            running: false,
            endpoint_id: None,
            error: None,
        }));
    }
    // Status reads never initialize transport or access identity files.
    let runtime = state.inner.iroh.inner.lock().await;
    Ok(Json(IrohStatus {
        enabled,
        running: runtime.server.is_some(),
        endpoint_id: runtime.identity.as_ref().map(|id| id.id().to_string()),
        error: runtime.error.clone(),
    }))
}
