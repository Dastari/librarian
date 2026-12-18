//! HTTP server service: binds the Axum app and runs it in a background task.
//!
//! Depends on the GraphQL service (and transitively database, auth). Start order is
//! ensured by the service manager; this service builds [AppState](crate::app::AppState)
//! and the router in [start](Service::start) and runs the server until [stop](Service::stop).

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use async_trait::async_trait;
use futures::Stream;
use tokio::sync::oneshot;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};
use tracing::info;

use crate::app::{AppState, build_app};
use crate::config::Config;
use crate::services::manager::{LongLivedConnectionGuard, Service, ServiceHealth, ServicesManager};

/// Wraps a long-lived HTTP response body stream so it ends cleanly as soon as the server's
/// HTTP shutdown token is cancelled, instead of keeping a connection open until the drain
/// timeout expires or leaking past `HttpServerService::stop`.
pub struct ShutdownStream<S> {
    inner: Pin<Box<S>>,
    cancel: Pin<Box<WaitForCancellationFutureOwned>>,
    _guard: Option<LongLivedConnectionGuard>,
}

impl<S> ShutdownStream<S> {
    pub fn new(
        inner: S,
        shutdown: CancellationToken,
        guard: Option<LongLivedConnectionGuard>,
    ) -> Self {
        Self {
            inner: Box::pin(inner),
            cancel: Box::pin(shutdown.cancelled_owned()),
            _guard: guard,
        }
    }
}

impl<S: Stream> Stream for ShutdownStream<S> {
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        if self.cancel.as_mut().poll(cx).is_ready() {
            return Poll::Ready(None);
        }
        self.inner.as_mut().poll_next(cx)
    }
}

/// Wrap an HTTP streaming body with the manager's HTTP shutdown token and active-connection tracking.
pub fn shutdown_aware_stream<S>(stream: S, manager: &ServicesManager) -> ShutdownStream<S> {
    ShutdownStream::new(
        stream,
        manager.http_shutdown_token(),
        Some(manager.track_long_lived_connection()),
    )
}

/// How long to wait for in-flight connections (e.g. GraphQL subscriptions held open by
/// websockets) to drain after graceful shutdown is signaled, before giving up and letting
/// the server task be abandoned.
const GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

/// Configuration for the HTTP server service (port and app config).
#[derive(Clone)]
pub struct HttpServerConfig {
    pub config: Arc<Config>,
}

/// HTTP server service: binds and serves the Axum app in a background task.
pub struct HttpServerService {
    manager: Arc<crate::services::ServicesManager>,
    config: Arc<Config>,
    /// JoinHandle for the server task; set in start(), taken in stop().
    join_handle: parking_lot::RwLock<Option<tokio::task::JoinHandle<Result<()>>>>,
    /// Send to trigger graceful server shutdown; set in start(), taken in stop().
    shutdown_tx: parking_lot::RwLock<Option<oneshot::Sender<()>>>,
}

impl HttpServerService {
    /// Create the service. Register with the manager (e.g. via builder) and call
    /// [start_all](crate::services::ServicesManager::start_all); [start](Service::start)
    /// will build the app and spawn the server task.
    pub fn new(manager: Arc<crate::services::ServicesManager>, config: Arc<Config>) -> Self {
        Self {
            manager,
            config,
            join_handle: parking_lot::RwLock::new(None),
            shutdown_tx: parking_lot::RwLock::new(None),
        }
    }

    /// Resolve the address to bind to from `config.host`. Falls back to `0.0.0.0`
    /// (previous hardcoded behavior) when host is unset/empty, or if set but not a
    /// parseable IP address (logged as a warning rather than failing startup).
    fn bind_ip(&self) -> IpAddr {
        const FALLBACK: IpAddr = IpAddr::V4(Ipv4Addr::UNSPECIFIED);

        match self.config.host.as_deref().map(str::trim) {
            Some(host) if !host.is_empty() => host.parse::<IpAddr>().unwrap_or_else(|err| {
                tracing::warn!(
                    host = %host,
                    error = %err,
                    "Invalid HOST value; falling back to 0.0.0.0"
                );
                FALLBACK
            }),
            _ => FALLBACK,
        }
    }
}

#[async_trait]
impl Service for HttpServerService {
    fn name(&self) -> &str {
        "http"
    }

    fn dependencies(&self) -> Vec<String> {
        vec!["graphql".to_string()]
    }

    async fn start(&self) -> Result<()> {
        info!(service = "http", "HTTP server service starting");
        self.manager.reset_http_shutdown_token();

        let db = self
            .manager
            .get_database()
            .await
            .map(|s| s.pool().clone())
            .ok_or_else(|| anyhow::anyhow!("database service not available"))?;
        let gql = self
            .manager
            .get_graphql()
            .await
            .ok_or_else(|| anyhow::anyhow!("graphql service not available"))?;
        let schema = gql
            .schema()
            .await
            .ok_or_else(|| anyhow::anyhow!("graphql schema not built"))?;

        let state = AppState {
            config: self.config.clone(),
            db,
            schema,
            services: self.manager.clone(),
        };

        let app = build_app(state).await;
        let bind_ip = self.bind_ip();
        let addr = SocketAddr::new(bind_ip, self.config.port);
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .context("HTTP server: bind failed")?;

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

        // `with_graceful_shutdown` lets in-flight requests (and axum::serve's own
        // connection-close handshake) complete instead of abandoning them mid-request
        // the moment shutdown is signaled.
        let serve_fut = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = shutdown_rx.await;
        });
        let join = tokio::spawn(async move { serve_fut.await.context("axum::serve") });

        *self.join_handle.write() = Some(join);
        *self.shutdown_tx.write() = Some(shutdown_tx);

        info!(service = "http", "HTTP server service started");
        info!(
            service = "http",
            "Listening on http://{}; GraphQL: http://localhost:{}/graphql", addr, self.config.port
        );
        Ok(())
    }

    async fn stop(&self) -> Result<()> {
        let started = Instant::now();
        let active_before = self.manager.active_long_lived_connections();
        // Signal long-lived WebSocket subscriptions and streaming media responses first so they
        // close cleanly while hyper drains short in-flight requests.
        self.manager.cancel_http_shutdown();

        let tx = self.shutdown_tx.write().take();
        let handle = self.join_handle.write().take();
        info!(
            service = "http",
            active_long_lived_connections = active_before,
            timeout_secs = GRACEFUL_SHUTDOWN_TIMEOUT.as_secs(),
            "HTTP server stopping: draining in-flight requests and closing {} long-lived connection(s)",
            active_before
        );
        if let Some(tx) = tx {
            let _ = tx.send(()); // signal with_graceful_shutdown to start draining
        }
        if let Some(h) = handle {
            let abort_handle = h.abort_handle();
            if tokio::time::timeout(GRACEFUL_SHUTDOWN_TIMEOUT, h)
                .await
                .is_err()
            {
                let active_after = self.manager.active_long_lived_connections();
                tracing::warn!(
                    service = "http",
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    timeout_secs = GRACEFUL_SHUTDOWN_TIMEOUT.as_secs(),
                    active_long_lived_connections_remaining = active_after,
                    "HTTP server graceful shutdown timed out after {}s ({} long-lived connection(s) still tracked); \
                     abandoning remaining in-flight connections",
                    GRACEFUL_SHUTDOWN_TIMEOUT.as_secs(),
                    active_after
                );
                abort_handle.abort();
            }
        }
        info!(
            service = "http",
            elapsed_ms = started.elapsed().as_millis() as u64,
            active_long_lived_connections_remaining = self.manager.active_long_lived_connections(),
            "HTTP server service stopped in {}ms",
            started.elapsed().as_millis()
        );
        Ok(())
    }

    async fn health(&self) -> Result<ServiceHealth> {
        if self.join_handle.read().is_some() {
            Ok(ServiceHealth::healthy())
        } else {
            Ok(ServiceHealth::unhealthy("server task not running"))
        }
    }

    fn provides_routes(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod shutdown_stream_tests {
    use super::*;
    use futures::StreamExt;

    #[tokio::test]
    async fn shutdown_aware_stream_terminates_immediately_on_http_shutdown() {
        let manager = ServicesManager::new();
        let pending = futures::stream::pending::<std::io::Result<bytes::Bytes>>();
        let mut stream = shutdown_aware_stream(pending, &manager);
        assert_eq!(manager.active_long_lived_connections(), 1);

        manager.cancel_http_shutdown();

        let next = tokio::time::timeout(Duration::from_millis(200), stream.next())
            .await
            .expect("stream should terminate promptly when HTTP shutdown is signaled");
        assert!(next.is_none(), "cancelled shutdown stream must yield EOF");

        drop(stream);
        assert_eq!(manager.active_long_lived_connections(), 0);
    }
}
