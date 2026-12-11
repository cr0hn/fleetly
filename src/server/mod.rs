//! HTTP server for the `/v1` contract in `docs/api.md`.
//!
//! # Running it
//!
//! ```no_run
//! # async fn run() -> fleetly::domain::Result<()> {
//! use fleetly::{domain::SystemClock, server, store};
//! use std::sync::Arc;
//!
//! server::init_logging(); // once per process: JSON logs on stderr, `RUST_LOG` filter
//! let store = store::Store::open(store::Config::new("/var/lib/fleetly"), Arc::new(SystemClock))?;
//! let cfg = server::ServerConfig::default(); // binds 127.0.0.1:7878
//! server::serve(cfg, store, async {
//!     let _ = tokio::signal::ctrl_c().await;
//! })
//! .await
//! # }
//! ```
//!
//! Limits (body size, attachment size, quotas, leases) come from the store's
//! [`crate::store::Config`]; [`ServerConfig`] only holds transport settings. `serve`
//! returns after the shutdown future resolves, in-flight requests finish, background
//! tasks stop, a final `wal_checkpoint(TRUNCATE)` runs and the store is dropped (which
//! releases the data directory lock), so the caller can reopen the store right away.

mod admin;
mod api;

pub(crate) use admin::verify_admin_socket;
pub use admin::{CreateToken, CreatedToken, admin_socket_path};

use crate::domain::{Error, ErrorCode, Result, SessionId};
use crate::store::Store;
use axum::Router;
use axum::extract::{MatchedPath, Request, State};
use axum::http::{HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};
use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// Contract version reported in `Fleetly-Api-Version` (docs/api.md section 13).
pub const API_VERSION: &str = "1.0.0-draft";

/// Transport settings. Everything else is in the store configuration.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Defaults to loopback; expose through Tailscale by binding its address explicitly.
    pub bind: SocketAddr,
    /// Browser origins allowed to call the API. Requests with any other `Origin` header
    /// are refused (bridges send none); empty means no browser origin is accepted.
    pub allowed_origins: Vec<String>,
    /// Upper bound of a claim long-poll; kept under typical proxy idle timeouts. The
    /// contract allows up to 30 s.
    pub claim_max_wait: Duration,
    /// Whole-request deadline for every endpoint (claims end earlier by their own bound).
    pub request_timeout: Duration,
    /// Lease, dispatch and expiry sweep, plus metadata purge.
    pub sweep_interval: Duration,
    /// `wal_checkpoint(TRUNCATE)` period.
    pub checkpoint_interval: Duration,
    /// Uploads buffered at the same time (each up to the attachment limit in memory).
    pub max_concurrent_uploads: usize,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([127, 0, 0, 1], 7878)),
            allowed_origins: Vec::new(),
            claim_max_wait: Duration::from_secs(30),
            request_timeout: Duration::from_secs(120),
            sweep_interval: Duration::from_secs(5),
            checkpoint_interval: Duration::from_secs(300),
            max_concurrent_uploads: 4,
        }
    }
}

/// Install the JSON log subscriber (level from `RUST_LOG`, default `info`). Call once
/// from the binary; logs carry ids, routes, codes and timings, never content or tokens.
pub fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .json()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

/// Bind `cfg.bind` and serve until `shutdown` resolves.
pub async fn serve(
    cfg: ServerConfig,
    store: Store,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let listener = TcpListener::bind(cfg.bind).await?;
    serve_on(listener, cfg, store, shutdown).await
}

/// Like [`serve`] on an already bound listener (tests bind port 0).
pub async fn serve_on(
    listener: TcpListener,
    cfg: ServerConfig,
    store: Store,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let stop = CancellationToken::new();
    let state = AppState {
        store: Arc::new(store),
        wake: Arc::new(Wake::default()),
        cfg: Arc::new(cfg),
        stop: stop.clone(),
        metrics: metrics_handle(),
    };
    let mut bg = spawn_background(&state);
    match admin::bind(&state.store.cfg.data_dir) {
        Ok(admin) => bg.push(spawn_admin(admin, &state)),
        // The API does not depend on it: keep serving, but say what stops working.
        Err(e) => tracing::warn!(
            error = %e.message,
            "admin socket unavailable: `fleetly token` and `fleetly status` need the server stopped"
        ),
    }
    let trigger = stop.clone();
    tokio::spawn(async move {
        tokio::select! {
            () = shutdown => trigger.cancel(),
            () = trigger.cancelled() => {}
        }
    });
    tracing::info!(addr = %listener.local_addr()?, "fleetly server listening");
    let app = router(state.clone());
    let served = axum::serve(listener, app)
        .with_graceful_shutdown(stop.clone().cancelled_owned())
        .await;
    stop.cancel();
    for t in bg {
        let _ = t.await;
    }
    let store = state.store.clone();
    drop(state);
    let res = tokio::task::spawn_blocking(move || {
        let r = store.checkpoint();
        release(store);
        r
    })
    .await
    .map_err(|_| Error::new(ErrorCode::InternalError, "shutdown task failed"))?;
    tracing::info!("fleetly server stopped");
    served?;
    res
}

/// Drop the last handle to the store once blocking calls of cancelled requests finish.
fn release(mut store: Arc<Store>) {
    for _ in 0..100 {
        match Arc::try_unwrap(store) {
            Ok(s) => return drop(s),
            Err(s) => {
                store = s;
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
    tracing::warn!("store still referenced at shutdown");
}

#[derive(Clone)]
pub(crate) struct AppState {
    pub store: Arc<Store>,
    pub wake: Arc<Wake>,
    pub cfg: Arc<ServerConfig>,
    pub stop: CancellationToken,
    pub metrics: PrometheusHandle,
}

impl AppState {
    /// Run a store call off the async runtime: the store blocks on SQLite.
    pub async fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Store) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || f(&store))
            .await
            .map_err(|_| Error::new(ErrorCode::InternalError, "store task failed"))?
    }
}

/// One `Notify` per session with a waiting claim. Entries are weak, so sessions nobody
/// waits for cost nothing; a waker that finds no waiter has nothing to wake.
#[derive(Default)]
pub(crate) struct Wake(Mutex<HashMap<SessionId, Weak<Notify>>>);

impl Wake {
    pub fn subscribe(&self, id: &SessionId) -> Arc<Notify> {
        let mut map = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(n) = map.get(id).and_then(Weak::upgrade) {
            return n;
        }
        map.retain(|_, w| w.strong_count() > 0);
        let n = Arc::new(Notify::new());
        map.insert(id.clone(), Arc::downgrade(&n));
        n
    }

    pub fn wake(&self, id: &SessionId) {
        let n = {
            let map = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            map.get(id).and_then(Weak::upgrade)
        };
        if let Some(n) = n {
            n.notify_waiters();
        }
    }

    pub fn wake_all(&self) {
        let all: Vec<_> = {
            let map = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            map.values().filter_map(Weak::upgrade).collect()
        };
        for n in all {
            n.notify_waiters();
        }
    }
}

fn metrics_handle() -> PrometheusHandle {
    static HANDLE: OnceLock<PrometheusHandle> = OnceLock::new();
    HANDLE
        .get_or_init(|| {
            let recorder = PrometheusBuilder::new().build_recorder();
            let handle = recorder.handle();
            if metrics::set_global_recorder(recorder).is_err() {
                tracing::warn!("a metrics recorder was already installed; /metrics stays empty");
            }
            handle
        })
        .clone()
}

fn spawn_background(state: &AppState) -> Vec<tokio::task::JoinHandle<()>> {
    let sweep = {
        let s = state.clone();
        let every = s.cfg.sweep_interval;
        periodic(s.stop.clone(), every, move || {
            let s = s.clone();
            async move {
                // Expiry, lease and dispatch timeouts, staged uploads and metadata purge.
                match s.call(Store::purge_expired).await {
                    Ok(()) => s.wake.wake_all(),
                    Err(e) => tracing::error!(code = %e.code, "sweep failed"),
                }
            }
        })
    };
    let checkpoint = {
        let s = state.clone();
        let every = s.cfg.checkpoint_interval;
        periodic(s.stop.clone(), every, move || {
            let s = s.clone();
            async move {
                if let Err(e) = s.call(Store::checkpoint).await {
                    tracing::error!(code = %e.code, "wal checkpoint failed");
                }
            }
        })
    };
    vec![sweep, checkpoint]
}

fn spawn_admin(listener: admin::OwnerOnly, state: &AppState) -> tokio::task::JoinHandle<()> {
    let app = admin::router(state.clone());
    let stop = state.stop.clone();
    let path = admin_socket_path(&state.store.cfg.data_dir);
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app)
            .with_graceful_shutdown(stop.cancelled_owned())
            .await
        {
            tracing::error!(error = %e, "admin socket stopped");
        }
        let _ = std::fs::remove_file(path);
    })
}

fn periodic<F, Fut>(stop: CancellationToken, every: Duration, f: F) -> tokio::task::JoinHandle<()>
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send,
{
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await;
        loop {
            tokio::select! {
                () = stop.cancelled() => return,
                _ = tick.tick() => f().await,
            }
        }
    })
}

fn router(state: AppState) -> Router {
    api::routes(&state)
        .fallback(|| async {
            api::ApiError(Error::new(
                ErrorCode::UnavailableOrForbidden,
                "no such endpoint",
            ))
        })
        .method_not_allowed_fallback(|| async {
            api::ApiError(Error::new(ErrorCode::InvalidRequest, "method not allowed"))
        })
        .layer(axum::middleware::from_fn_with_state(state.clone(), observe))
        .with_state(state)
}

tokio::task_local! {
    /// Request id of the request being served, for error bodies.
    pub(crate) static REQUEST_ID: String;
}

/// Request id, Origin check, deadline, headers, one log line and metrics per request.
/// Logs only method, route template, status and timing: never URIs, headers or bodies.
async fn observe(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let id = uuid::Uuid::now_v7().to_string();
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map_or("unmatched", MatchedPath::as_str)
        .to_owned();
    let method = req.method().as_str().to_owned();
    let started = Instant::now();
    let origin_ok = req.headers().get("origin").is_none_or(|o| {
        o.to_str()
            .is_ok_and(|o| state.cfg.allowed_origins.iter().any(|a| a == o))
    });
    let timeout = state.cfg.request_timeout;
    let mut res = REQUEST_ID
        .scope(id.clone(), async move {
            if !origin_ok {
                return api::ApiError(Error::new(
                    ErrorCode::InvalidRequest,
                    "cross-origin requests are not accepted",
                ))
                .into_response();
            }
            match tokio::time::timeout(timeout, next.run(req)).await {
                Ok(r) => r,
                Err(_) => api::ApiError(Error::new(ErrorCode::InternalError, "request timed out"))
                    .into_response(),
            }
        })
        .await;
    let h = res.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&id) {
        h.insert("fleetly-request-id", v);
    }
    h.insert("fleetly-api-version", HeaderValue::from_static(API_VERSION));
    let status = res.status();
    let secs = started.elapsed().as_secs_f64();
    metrics::counter!("fleetly_http_requests_total", "route" => route.clone(), "method" => method.clone(), "status" => status.as_u16().to_string()).increment(1);
    metrics::histogram!("fleetly_http_request_duration_seconds", "route" => route.clone())
        .record(secs);
    if status.is_server_error() {
        tracing::warn!(request_id = %id, %method, %route, status = status.as_u16(), latency_ms = secs * 1000.0, "request");
    } else if status.is_success() && matches!(route.as_str(), "/v1/heartbeat" | "/v1/claim") {
        // One line per heartbeat and claim would grow service logs without bound.
        tracing::debug!(request_id = %id, %method, %route, status = status.as_u16(), latency_ms = secs * 1000.0, "request");
    } else {
        tracing::info!(request_id = %id, %method, %route, status = status.as_u16(), latency_ms = secs * 1000.0, "request");
    }
    res
}

/// HTTP status of each stable error code (docs/api.md section 6).
pub(crate) fn status_of(code: ErrorCode) -> StatusCode {
    use ErrorCode as C;
    match code {
        C::InvalidRequest => StatusCode::BAD_REQUEST,
        C::Unauthenticated => StatusCode::UNAUTHORIZED,
        C::UnavailableOrForbidden => StatusCode::NOT_FOUND,
        C::StaleGeneration
        | C::StaleClaim
        | C::SessionLeaseHeld
        | C::InvalidState
        | C::AlreadyReplied
        | C::IdempotencyConflict => StatusCode::CONFLICT,
        C::Expired => StatusCode::GONE,
        C::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        C::UnsupportedCapability | C::DelegationTooDeep => StatusCode::UNPROCESSABLE_ENTITY,
        C::QuotaExceeded => StatusCode::TOO_MANY_REQUESTS,
        C::InternalError => StatusCode::INTERNAL_SERVER_ERROR,
        C::StorageUnavailable => StatusCode::SERVICE_UNAVAILABLE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_code_maps_to_the_contract_status() {
        use ErrorCode as C;
        let table = [
            (C::InvalidRequest, 400),
            (C::Unauthenticated, 401),
            (C::UnavailableOrForbidden, 404),
            (C::StaleGeneration, 409),
            (C::StaleClaim, 409),
            (C::SessionLeaseHeld, 409),
            (C::InvalidState, 409),
            (C::AlreadyReplied, 409),
            (C::IdempotencyConflict, 409),
            (C::Expired, 410),
            (C::PayloadTooLarge, 413),
            (C::UnsupportedCapability, 422),
            (C::DelegationTooDeep, 422),
            (C::QuotaExceeded, 429),
            (C::InternalError, 500),
            (C::StorageUnavailable, 503),
        ];
        for (c, s) in table {
            assert_eq!(status_of(c).as_u16(), s, "{c}");
        }
    }

    #[tokio::test]
    async fn wake_reaches_a_registered_waiter_and_forgets_dropped_ones() {
        let w = Wake::default();
        let id = SessionId::from("s1");
        let n = w.subscribe(&id);
        {
            let notified = n.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            w.wake(&id);
            tokio::time::timeout(Duration::from_millis(100), notified)
                .await
                .expect("woken");
        }
        drop(n);
        w.wake(&id);
        let _ = w.subscribe(&SessionId::from("s2"));
        assert_eq!(w.0.lock().unwrap().len(), 1, "dead entries pruned");
    }
}
