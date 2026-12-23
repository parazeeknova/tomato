//! Tomato Live — high-concurrency order dispatch and live delivery tracking backend.

pub mod auth;
pub mod config;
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

use std::sync::Arc;

use axum::http::{StatusCode, header};
use axum::middleware::from_fn;
use axum::response::IntoResponse;
use axum::{Json, Router};
use serde::Serialize;
use tower_http::cors::CorsLayer;
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use tower_http::trace::TraceLayer;
use utoipa::{OpenApi, ToSchema};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use utoipa_scalar::{Scalar, Servable};

use crate::config::AppConfig;
use crate::telemetry::{render_prometheus_metrics, track_http_metrics};

/// Shared application state injected into Axum handlers.
#[derive(Clone, Debug)]
pub struct AppState {
    /// Loaded typed configuration.
    pub config: Arc<AppConfig>,
}

/// Response body for `GET /health`.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct HealthResponse {
    /// Service liveness indicator.
    pub status: &'static str,
    /// Service name.
    pub service: &'static str,
    /// Current crate version.
    pub version: &'static str,
}

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Tomato Live API",
        version = env!("CARGO_PKG_VERSION"),
        description = "High-concurrency order dispatch and live delivery tracking backend."
    ),
    tags(
        (name = "system", description = "Health, metrics, and service metadata endpoints")
    )
)]
struct ApiDoc;

/// Checks service liveness.
#[utoipa::path(
    get,
    path = "/health",
    tag = "system",
    responses(
        (status = 200, description = "Service is healthy", body = HealthResponse)
    )
)]
async fn health() -> (StatusCode, Json<HealthResponse>) {
    (
        StatusCode::OK,
        Json(HealthResponse {
            status: "ok",
            service: "tomato-live",
            version: env!("CARGO_PKG_VERSION"),
        }),
    )
}

/// Exposes Prometheus-format runtime and HTTP metrics.
async fn metrics_endpoint() -> impl IntoResponse {
    let body = render_prometheus_metrics();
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
/// Prometheus metrics (`/metrics`), and request timing/metrics middleware.
pub fn build_router(state: AppState) -> Router {
    let _ = telemetry::init_prometheus_recorder();

    let (router, api) = OpenApiRouter::with_openapi(ApiDoc::openapi())
        .routes(routes!(health))
        .split_for_parts();

    let openapi_json = api.clone();

    router
        .route("/metrics", axum::routing::get(metrics_endpoint))
        .route(
            "/openapi.json",
            axum::routing::get(move || {
                let spec = openapi_json.clone();
                async move { Json(spec) }
            }),
        )
        .merge(Scalar::with_url("/docs", api))
        .layer(from_fn(track_http_metrics))
        .layer(TraceLayer::new_for_http())
        .layer(CorsLayer::permissive())
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
        .with_state(state)
}
