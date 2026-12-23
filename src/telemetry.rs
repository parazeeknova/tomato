use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// Initializes structured JSON tracing output to stdout.
///
/// When compiled with `--features otel` and `OTEL_EXPORTER_OTLP_ENDPOINT` is configured,
/// an OpenTelemetry OTLP layer can be attached here in the observability phase.
pub fn init_telemetry(otel_endpoint: Option<&str>) {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,tomato=debug,tower_http=info"));

    let fmt_layer = tracing_subscriber::fmt::layer()
        .json()
        .with_current_span(true)
        .with_target(true);

    let registry = tracing_subscriber::registry().with(filter).with(fmt_layer);

    if let Some(endpoint) = otel_endpoint {
        tracing::info!(otel_endpoint = %endpoint, "otel endpoint configured");
    }

    let _ = registry.try_init();
}
