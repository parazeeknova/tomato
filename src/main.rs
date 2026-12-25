use std::sync::Arc;

use axum::serve::ListenerExt;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tomato::config::AppConfig;
use tomato::telemetry::{init_telemetry, spawn_runtime_metrics_collector};
use tomato::{build_router, connect_state};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let config = Arc::new(AppConfig::from_env()?);
    let telemetry_guard = init_telemetry(&config);
    let shutdown = CancellationToken::new();

    let metrics_task =
        spawn_runtime_metrics_collector(config.metrics_log_interval_secs, shutdown.clone());

    let mut state = connect_state(Arc::clone(&config)).await?;
    state.shutdown = shutdown.clone();
    let dispatch_flusher_task = tomato::orders::spawn_dispatch_outbox_flusher(
        state.db.clone(),
        state.redis.clone(),
        shutdown.clone(),
    );
    let offline_sweeper_task = tomato::locations::spawn_offline_sweeper(
        state.redis.clone(),
        config.rider_offline_ms,
        shutdown.clone(),
    );
    let dispatch_worker_task = tomato::dispatch::spawn_dispatch_worker(
        state.db.clone(),
        config.redis_url.clone(),
        state.redis.clone(),
        config.offer_timeout_ms,
        config.rider_offline_ms,
        shutdown.clone(),
    );
    let timeout_sweeper_task = tomato::dispatch::spawn_timeout_sweeper(
        state.db.clone(),
        state.redis.clone(),
        shutdown.clone(),
    );
    let reconciler_task = tomato::dispatch::spawn_reconciler(
        state.db.clone(),
        state.redis.clone(),
        config.offer_timeout_ms,
        config.rider_offline_ms,
        state.dispatch_wake.clone(),
        shutdown.clone(),
    );
    let tracking_pubsub_task = tomato::tracking::spawn_pubsub_multiplexer(
        config.redis_url.clone(),
        state.tracking_hub.clone(),
        shutdown.clone(),
    );
    let bind_addr = config.bind_addr();
    let app = build_router(state);

    let listener = TcpListener::bind(&bind_addr).await?.tap_io(|stream| {
        if let Err(err) = stream.set_nodelay(true) {
            tracing::debug!(error = %err, "failed to set TCP_NODELAY");
        }
    });
    tracing::info!(
        addr = %bind_addr,
        version = env!("CARGO_PKG_VERSION"),
        app_env = %config.app_env,
        log_format = ?config.log_format,
        llm_model = %config.llm_model,
        eval_hooks_enabled = config.enable_eval_hooks,
        metrics_endpoint = "/metrics",
        docs_endpoint = "/docs",
        "tomato_server listening"
    );

    let shutdown_clone = shutdown.clone();
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown_signal().await;
        shutdown_clone.cancel();
    })
    .await?;

    let _ = tracking_pubsub_task.await;
    let _ = reconciler_task.await;
    let _ = timeout_sweeper_task.await;
    let _ = dispatch_worker_task.await;
    let _ = offline_sweeper_task.await;
    let _ = dispatch_flusher_task.await;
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
