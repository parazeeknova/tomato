//! Tomato Live — high-concurrency order dispatch and live delivery tracking backend.

pub mod auth;
pub mod config;
pub mod dashboard;
pub mod dispatch;
pub mod error;
pub mod eval;
pub mod locations;
pub mod middleware;
pub mod orders;
pub mod payments;
pub mod support;
pub mod telemetry;
pub mod tracking;

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::header::HeaderName;
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{Next, from_fn};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use redis::aio::ConnectionManager;
use serde::Serialize;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tower_http::cors::CorsLayer;
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use tower_http::sensitive_headers::SetSensitiveRequestHeadersLayer;
use tower_http::trace::TraceLayer;
use utoipa::{OpenApi, ToSchema};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use utoipa_scalar::{Scalar, Servable};

use crate::config::AppConfig;
use crate::error::AppError;
use crate::telemetry::track_http_metrics;

/// Timeout for individual dependency checks in `GET /health`.
const HEALTH_CHECK_TIMEOUT: Duration = Duration::from_secs(2);

/// Timeout applied to non-SSE HTTP requests to prevent hung connections.
const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Shared application state injected into Axum handlers.
#[derive(Clone)]
pub struct AppState {
    /// Loaded typed configuration.
    pub config: Arc<AppConfig>,
    /// PostgreSQL 19 connection pool.
    pub db: PgPool,
    /// Multiplexed auto-reconnecting Redis 8.6 connection manager.
    pub redis: ConnectionManager,
    /// Shared in-memory SSE fan-out hub fed by one Redis `PSUBSCRIBE` connection.
    pub tracking_hub: tracking::TrackingHub,
    /// Signal waking the dispatch reconciler immediately when a rider frees a capacity slot.
    pub dispatch_wake: Arc<tokio::sync::Notify>,
    /// Shared shutdown token so long-lived SSE streams terminate cleanly on graceful shutdown.
    pub shutdown: tokio_util::sync::CancellationToken,
}

impl fmt::Debug for AppState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppState")
            .field("config", &self.config)
            .field("db_size", &self.db.size())
            .field("active_tracking_topics", &self.tracking_hub.active_topics())
            .finish_non_exhaustive()
    }
}

/// Connects PostgreSQL 19 + Redis 8.6, runs embedded SQLx migrations, and builds [`AppState`].
///
/// # Errors
///
/// Returns [`AppError`] if connecting to either store or running migrations fails.
pub async fn connect_state(config: Arc<AppConfig>) -> Result<AppState, AppError> {
    let max_conns = std::env::var("DATABASE_MAX_CONNECTIONS")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(32);
    let db = PgPoolOptions::new()
        .max_connections(max_conns)
        .acquire_timeout(Duration::from_secs(15))
        .connect(&config.database_url)
        .await
        .map_err(|err| {
            tracing::error!(error = %err, "failed to connect to PostgreSQL");
            AppError::ServiceUnavailable {
                message: "PostgreSQL connection failed".to_owned(),
            }
        })?;

    sqlx::migrate!("./migrations")
        .run(&db)
        .await
        .map_err(AppError::internal)?;

    let redis_client = redis::Client::open(config.redis_url.as_str()).map_err(|err| {
        tracing::error!(error = %err, "invalid Redis URL");
        AppError::ServiceUnavailable {
            message: "Redis configuration invalid".to_owned(),
        }
    })?;

    let redis = ConnectionManager::new(redis_client).await.map_err(|err| {
        tracing::error!(error = %err, "failed to connect to Redis");
        AppError::ServiceUnavailable {
            message: "Redis connection failed".to_owned(),
        }
    })?;

    Ok(AppState {
        config,
        db,
        redis,
        tracking_hub: tracking::TrackingHub::new(),
        dispatch_wake: Arc::new(tokio::sync::Notify::new()),
        shutdown: tokio_util::sync::CancellationToken::new(),
    })
}

/// Response body for `GET /health`.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct HealthResponse {
    /// Overall service liveness indicator (`"ok"`).
    pub status: &'static str,
    /// Service name.
    pub service: &'static str,
    /// Current crate version.
    pub version: &'static str,
    /// PostgreSQL connectivity indicator (`"ok"`).
    pub postgres: &'static str,
    /// Redis connectivity indicator (`"ok"`).
    pub redis: &'static str,
}

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Tomato Live API",
        version = env!("CARGO_PKG_VERSION"),
        description = "High-concurrency order dispatch and live delivery tracking backend."
    ),
    tags(
        (name = "system", description = "Health, metrics, and service metadata endpoints"),
        (name = "auth", description = "JWT identity and RBAC endpoints"),
        (name = "eval", description = "Evaluation actor seeding hooks"),
        (name = "orders", description = "Order lifecycle, state machine, and PG19 idempotency"),
        (name = "payments", description = "Signed payment webhooks and deduplication"),
        (name = "locations", description = "Rider GPS GEO/heartbeat ingestion and offline sweeping"),
        (name = "dispatch", description = "Async dispatch offers, lock-ordered accept, batching, and surge"),
        (name = "tracking", description = "SSE live tracking backed by shared PSUBSCRIBE multiplexer"),
        (name = "support", description = "Grounded Meta Muse Ember 1.1 support and delay classification")
    )
)]
struct ApiDoc;

/// Checks live PostgreSQL 19 and Redis 8.6 connectivity.
#[utoipa::path(
    get,
    path = "/health",
    tag = "system",
    responses(
        (status = 200, description = "Service and dependencies are healthy", body = HealthResponse),
        (status = 503, description = "Dependency unavailable", body = error::ErrorEnvelope)
    )
)]
async fn health(
    State(state): State<AppState>,
) -> Result<(StatusCode, Json<HealthResponse>), AppError> {
    let pg_check = tokio::time::timeout(
        HEALTH_CHECK_TIMEOUT,
        sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&state.db),
    )
    .await;

    if !matches!(pg_check, Ok(Ok(1))) {
        tracing::error!("health check failed for PostgreSQL");
        return Err(AppError::ServiceUnavailable {
            message: "PostgreSQL health check failed".to_owned(),
        });
    }

    let mut conn = state.redis.clone();
    let redis_check = tokio::time::timeout(
        HEALTH_CHECK_TIMEOUT,
        redis::cmd("PING").query_async::<String>(&mut conn),
    )
    .await;

    if !matches!(redis_check, Ok(Ok(ref pong)) if pong == "PONG") {
        tracing::error!("health check failed for Redis");
        return Err(AppError::ServiceUnavailable {
            message: "Redis health check failed".to_owned(),
        });
    }

    Ok((
        StatusCode::OK,
        Json(HealthResponse {
            status: "ok",
            service: "tomato-live",
            version: env!("CARGO_PKG_VERSION"),
            postgres: "ok",
            redis: "ok",
        }),
    ))
}

/// Explicit allowlist of paths served by Tomato Live.
///
/// Any path outside this list (for example `/.vscode/sftp.json`, `/info.php`, `/@vite/env`,
/// `/actuator/env`) is rejected immediately before Redis rate limiting, Prometheus path labeling,
/// or INFO/WARN access logging.
#[must_use]
pub fn is_allowed_path(path: &str) -> bool {
    matches!(
        path,
        "/" | "/health"
            | "/metrics"
            | "/docs"
            | "/openapi.json"
            | "/favicon.ico"
            | "/favicon.svg"
            | "/dashboard/stats"
            | "/dashboard/logs"
            | "/static/dashboard.css"
            | "/static/dashboard.js"
            | "/static/htmx.js"
            | "/api/auth/me"
            | "/api/auth/login"
            | "/api/eval/actors"
            | "/api/orders"
            | "/api/payments/webhook"
            | "/api/dispatch/surge"
            | "/api/support/ask"
    ) || path.starts_with("/docs/")
        || path.starts_with("/api/orders/")
        || path.starts_with("/api/riders/")
}

/// Immediately rejects unknown scanner/probe paths with a standard `404` envelope without
/// hitting Redis, bloating Prometheus labels, or spamming access logs.
async fn route_allowlist(req: Request, next: Next) -> Response {
    if !is_allowed_path(req.uri().path()) {
        metrics::counter!("blocked_scanner_probes_total").increment(1);
        tracing::trace!(
            method = %req.method(),
            path = %req.uri().path().chars().take(64).collect::<String>(),
            "blocked unknown route probe"
        );
        return (
            StatusCode::NOT_FOUND,
            Json(error::ErrorEnvelope {
                error: error::ErrorBody {
                    code: "NOT_FOUND".to_owned(),
                    message: "Route not found".to_owned(),
                    details: serde_json::json!({}),
                },
            }),
        )
            .into_response();
    }
    next.run(req).await
}

/// Strict CSP applied to the dashboard and API routes (Scalar `/docs` manages its own CDN/inline
/// assets and is excluded).
const DEFAULT_CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; font-src 'self'; frame-ancestors 'none'; base-uri 'self'; form-action 'self'";

/// Applies baseline security response headers to every HTTP response.
async fn security_headers(req: Request, next: Next) -> Response {
    let path = req.uri().path();
    let is_docs = path == "/docs" || path.starts_with("/docs/");
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    if !is_docs {
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(DEFAULT_CSP),
        );
    }
    resp
}

/// Enforces [`HTTP_REQUEST_TIMEOUT`] on standard API routes while allowing long-lived SSE
/// `/track` streams to stay open.
async fn request_timeout(req: Request, next: Next) -> Response {
    if req.uri().path().ends_with("/track") {
        return next.run(req).await;
    }

    tokio::time::timeout(HTTP_REQUEST_TIMEOUT, next.run(req))
        .await
        .unwrap_or_else(|_| {
            (
                StatusCode::REQUEST_TIMEOUT,
                Json(error::ErrorEnvelope {
                    error: error::ErrorBody {
                        code: "REQUEST_TIMEOUT".to_owned(),
                        message: "Request timed out".to_owned(),
                        details: serde_json::json!({}),
                    },
                }),
            )
                .into_response()
        })
}

/// Exposes Prometheus-format runtime and HTTP metrics.
async fn metrics_endpoint() -> impl IntoResponse {
    let body = telemetry::render_prometheus_metrics();
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
}

/// Builds the full Axum [`Router`] with OpenAPI JSON (`/openapi.json`), Scalar UI (`/docs`),
/// Prometheus metrics (`/metrics`), auth/eval/orders/payments routes, and metrics middleware.
pub fn build_router(state: AppState) -> Router {
    let _ = telemetry::init_prometheus_recorder();

    let (router, api) = OpenApiRouter::with_openapi(ApiDoc::openapi())
        .routes(routes!(health))
        .merge(auth::router())
        .merge(eval::router())
        .merge(orders::router())
        .merge(payments::router())
        .merge(locations::router())
        .merge(dispatch::router())
        .merge(tracking::router())
        .merge(support::router())
        .split_for_parts();

    let openapi_json = api.clone();

    router
        .merge(dashboard::router())
        .route("/metrics", axum::routing::get(metrics_endpoint))
        .route(
            "/openapi.json",
            axum::routing::get(move || {
                let spec = openapi_json.clone();
                async move { Json(spec) }
            }),
        )
        .merge(Scalar::with_url("/docs", api))
        .layer(axum::extract::DefaultBodyLimit::max(1024 * 1024))
        .layer(from_fn(request_timeout))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            middleware::rate_limit,
        ))
        .layer(from_fn(track_http_metrics))
        .layer(
            TraceLayer::new_for_http().make_span_with(|req: &axum::http::Request<_>| {
                let path: String = req.uri().path().chars().take(128).collect();
                tracing::info_span!(
                    "http_request",
                    method = %req.method(),
                    path = %path,
                    version = ?req.version(),
                )
            }),
        )
        .layer(SetSensitiveRequestHeadersLayer::new([
            header::AUTHORIZATION,
            HeaderName::from_static("x-signature"),
        ]))
        .layer(from_fn(route_allowlist))
        .layer(from_fn(security_headers))
        .layer(CorsLayer::permissive())
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_permits_app_routes_and_blocks_scanners() {
        for allowed in [
            "/",
            "/health",
            "/docs",
            "/docs/scalar",
            "/openapi.json",
            "/metrics",
            "/favicon.ico",
            "/dashboard/stats",
            "/dashboard/logs",
            "/static/dashboard.css",
            "/static/dashboard.js",
            "/static/htmx.js",
            "/api/auth/me",
            "/api/auth/login",
            "/api/eval/actors",
            "/api/orders",
            "/api/orders/123/status",
            "/api/riders/123/offers",
            "/api/payments/webhook",
            "/api/dispatch/surge",
            "/api/support/ask",
        ] {
            assert!(is_allowed_path(allowed), "expected allowed: {allowed}");
        }

        for blocked in [
            "/.vscode/sftp.json",
            "/info.php",
            "/@vite/env",
            "/actuator/env",
            "/config.json",
            "/telescope/requests",
            "/trace.axd",
            "/debug/default/view",
            "/robots.txt",
            "/wp-admin/login.php",
        ] {
            assert!(!is_allowed_path(blocked), "expected blocked: {blocked}");
        }
    }
}
