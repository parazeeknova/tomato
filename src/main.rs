use std::sync::Arc;

use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tomato::config::AppConfig;
use tomato::telemetry::{init_telemetry, spawn_runtime_metrics_collector};
use tomato::{AppState, build_router};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let config = AppConfig::from_env()?;
    let telemetry_guard = init_telemetry(&config);
    let shutdown = CancellationToken::new();

    let metrics_task =
        spawn_runtime_metrics_collector(config.metrics_log_interval_secs, shutdown.clone());

    let bind_addr = config.bind_addr();
    let app = build_router(AppState {
        config: Arc::new(config.clone()),
    });

    let listener = TcpListener::bind(&bind_addr).await?;
    tracing::info!(
        addr = %bind_addr,
        version = env!("CARGO_PKG_VERSION"),
        app_env = %config.app_env,
        log_format = ?config.log_format,
        llm_model = %config.llm_model,
        metrics_endpoint = "/metrics",
        docs_endpoint = "/docs",
        "tomato_server listening"
    );

    let shutdown_clone = shutdown.clone();
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            shutdown_clone.cancel();
        })
        .await?;

    let _ = metrics_task.await;
    telemetry_guard.shutdown();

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
