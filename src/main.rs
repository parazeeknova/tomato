use std::sync::Arc;

use tokio::net::TcpListener;
use tomato::config::AppConfig;
use tomato::telemetry::init_telemetry;
use tomato::{AppState, build_router};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let config = AppConfig::from_env()?;
    init_telemetry(config.otel_exporter_otlp_endpoint.as_deref());

    let bind_addr = config.bind_addr();
    let app = build_router(AppState {
        config: Arc::new(config),
    });

    let listener = TcpListener::bind(&bind_addr).await?;
    tracing::info!(addr = %bind_addr, version = env!("CARGO_PKG_VERSION"), "tomato_server listening");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            tracing::error!(error = %err, "failed to listen for ctrl-c");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            },
            Err(err) => {
                tracing::error!(error = %err, "failed to listen for SIGTERM");
            },
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }

    tracing::info!("shutdown signal received, draining connections");
}
