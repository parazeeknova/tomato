use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::extract::{MatchedPath, Request};
use axum::middleware::Next;
use axum::response::Response;
use chrono::Utc;
use metrics::{counter, gauge, histogram};
use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::format::FmtSpan;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;

use crate::config::{AppConfig, LogFormat};

static PROMETHEUS_HANDLE: OnceLock<PrometheusHandle> = OnceLock::new();

/// Maximum number of recent structured log entries retained in memory for the live dashboard.
const LOG_RING_CAPACITY: usize = 200;

/// Monotonic sequence ID assigned to each captured log entry.
static LOG_SEQ: AtomicU64 = AtomicU64::new(1);

/// In-memory ring buffer storing recent sanitized log entries (zero DB/Redis writes).
static LOG_RING: OnceLock<Mutex<VecDeque<LogEntry>>> = OnceLock::new();

/// Sanitized log entry displayed on the live dashboard.
#[derive(Debug, Clone)]
pub struct LogEntry {
    /// Monotonic event sequence number.
    pub seq: u64,
    /// UTC timestamp formatted as `HH:MM:SS.mmm`.
    pub timestamp: String,
    /// Level string (`ERROR`, `WARN`, `INFO`, `DEBUG`, `TRACE`).
    pub level: &'static str,
    /// Tracing target module.
    pub target: String,
    /// Primary log message.
    pub message: String,
    /// Compact redacted key=value fields string.
    pub fields: String,
}

fn log_ring() -> &'static Mutex<VecDeque<LogEntry>> {
    LOG_RING.get_or_init(|| Mutex::new(VecDeque::with_capacity(LOG_RING_CAPACITY)))
}

fn is_sensitive_field(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("token")
        || lower.contains("secret")
        || lower.contains("password")
        || lower.contains("authorization")
        || lower.contains("signature")
        || lower.contains("api_key")
}

#[derive(Default)]
struct LogFieldVisitor {
    message: String,
    fields: Vec<String>,
}

impl LogFieldVisitor {
    fn push_kv(&mut self, field: &Field, raw: &str) {
        let name = field.name();
        if name == "message" {
            self.message = raw.chars().take(200).collect();
            return;
        }
        let val = if is_sensitive_field(name) {
            "[REDACTED]".to_owned()
        } else {
            raw.replace(['\r', '\n'], " ").chars().take(120).collect()
        };
        if self.fields.len() < 8 {
            self.fields.push(format!("{name}={val}"));
        }
    }
}

impl Visit for LogFieldVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.push_kv(field, &format!("{value:?}"));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.push_kv(field, value);
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.push_kv(field, &value.to_string());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.push_kv(field, &value.to_string());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.push_kv(field, &value.to_string());
    }
}

struct RingBufferLayer;

impl<S: Subscriber> tracing_subscriber::Layer<S> for RingBufferLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        let level = match *meta.level() {
            tracing::Level::ERROR => "ERROR",
            tracing::Level::WARN => "WARN",
            tracing::Level::INFO => "INFO",
            // Keep the 200-entry dashboard ring focused on actionable operational events.
            tracing::Level::DEBUG | tracing::Level::TRACE => return,
        };
        let mut visitor = LogFieldVisitor::default();
        event.record(&mut visitor);
        let entry = LogEntry {
            seq: LOG_SEQ.fetch_add(1, Ordering::Relaxed),
            timestamp: Utc::now().format("%H:%M:%S%.3f").to_string(),
            level,
            target: meta.target().to_owned(),
            message: visitor.message,
            fields: visitor.fields.join(" "),
        };
        if let Ok(mut ring) = log_ring().lock() {
            if ring.len() >= LOG_RING_CAPACITY {
                let _ = ring.pop_front();
            }
            ring.push_back(entry);
        }
    }
}

/// Returns recent sanitized log entries (newest first), optionally filtered by level.
#[must_use]
pub fn recent_logs(level_filter: Option<&str>, limit: usize) -> Vec<LogEntry> {
    let filter_upper = level_filter
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("ALL"))
        .map(str::to_ascii_uppercase);
    let Ok(ring) = log_ring().lock() else {
        return Vec::new();
    };
    ring.iter()
        .rev()
        .filter(|entry| filter_upper.as_deref().is_none_or(|lvl| entry.level == lvl))
        .take(limit.min(LOG_RING_CAPACITY))
        .cloned()
        .collect()
}

/// Guard holding active OpenTelemetry providers so buffered telemetry flushes on shutdown.
#[derive(Debug, Default)]
pub struct TelemetryGuard {
    #[cfg(feature = "otel")]
    tracer_provider: Option<opentelemetry_sdk::trace::SdkTracerProvider>,
    #[cfg(feature = "otel")]
    meter_provider: Option<opentelemetry_sdk::metrics::SdkMeterProvider>,
}

impl TelemetryGuard {
    /// Gracefully flushes and shuts down any active OpenTelemetry exporters.
    #[cfg_attr(not(feature = "otel"), allow(clippy::missing_const_for_fn))]
    pub fn shutdown(self) {
        #[cfg(feature = "otel")]
        {
            if let Some(provider) = self.tracer_provider
                && let Err(err) = provider.shutdown()
            {
                tracing::warn!(error = %err, "failed to flush OpenTelemetry tracer provider");
            }
            if let Some(provider) = self.meter_provider
                && let Err(err) = provider.shutdown()
            {
                tracing::warn!(error = %err, "failed to flush OpenTelemetry meter provider");
            }
        }
    }
}

/// Initializes the global Prometheus recorder (idempotent across parallel tests).
pub fn init_prometheus_recorder() -> Option<PrometheusHandle> {
    if let Some(handle) = PROMETHEUS_HANDLE.get() {
        return Some(handle.clone());
    }

    let buckets = [
        0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0,
    ];
    let builder = match PrometheusBuilder::new().set_buckets(&buckets) {
        Ok(b) => b,
        Err(err) => {
            tracing::warn!(error = %err, "invalid prometheus histogram buckets; using defaults");
            PrometheusBuilder::new()
        },
    };
    let handle = match builder.install_recorder() {
        Ok(h) => h,
        Err(err) => {
            tracing::warn!(error = %err, "prometheus recorder already installed or failed to init");
            return PROMETHEUS_HANDLE.get().cloned();
        },
    };

    let _ = PROMETHEUS_HANDLE.set(handle.clone());
    Some(handle)
}

/// Renders the latest Prometheus exposition text for `GET /metrics`.
#[must_use]
pub fn render_prometheus_metrics() -> String {
    init_prometheus_recorder().map_or_else(
        || "# metrics recorder unavailable\n".to_owned(),
        |h| h.render(),
    )
}

#[cfg(feature = "otel")]
fn init_otel_providers(
    service_name: &str,
    endpoint: &str,
) -> Result<
    (
        opentelemetry_sdk::trace::SdkTracerProvider,
        opentelemetry_sdk::metrics::SdkMeterProvider,
    ),
    Box<dyn std::error::Error + Send + Sync>,
> {
    use opentelemetry::KeyValue;
    use opentelemetry_otlp::{MetricExporter, SpanExporter, WithExportConfig};
    use opentelemetry_sdk::Resource;
    use opentelemetry_sdk::metrics::SdkMeterProvider;
    use opentelemetry_sdk::trace::SdkTracerProvider;

    let resource = Resource::builder()
        .with_service_name(service_name.to_owned())
        .with_attributes([KeyValue::new("service.version", env!("CARGO_PKG_VERSION"))])
        .build();

    let span_exporter = SpanExporter::builder()
        .with_tonic()
        .with_endpoint(endpoint)
        .build()?;

    let tracer_provider = SdkTracerProvider::builder()
        .with_batch_exporter(span_exporter)
        .with_resource(resource.clone())
        .build();

    let metric_exporter = MetricExporter::builder()
        .with_tonic()
        .with_endpoint(endpoint)
        .build()?;

    let meter_provider = SdkMeterProvider::builder()
        .with_periodic_exporter(metric_exporter)
        .with_resource(resource)
        .build();

    opentelemetry::global::set_tracer_provider(tracer_provider.clone());
    opentelemetry::global::set_meter_provider(meter_provider.clone());

    Ok((tracer_provider, meter_provider))
}

/// Initializes structured tracing (colored pretty/compact logs in dev, JSON in prod),
/// Prometheus metrics recorder, and optional OpenTelemetry OTLP traces & metrics.
#[must_use]
pub fn init_telemetry(config: &AppConfig) -> TelemetryGuard {
    let _ = init_prometheus_recorder();

    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,tomato=debug,tower_http=info"));

    #[cfg_attr(not(feature = "otel"), allow(unused_mut))]
    let mut guard = TelemetryGuard::default();

    #[cfg(feature = "otel")]
    let otel_layer = if let Some(endpoint) = config.otel_exporter_otlp_endpoint.as_deref() {
        match init_otel_providers(&config.otel_service_name, endpoint) {
            Ok((tracer_provider, meter_provider)) => {
                use opentelemetry::trace::TracerProvider;
                let tracer = tracer_provider.tracer(config.otel_service_name.clone());
                guard.tracer_provider = Some(tracer_provider);
                guard.meter_provider = Some(meter_provider);
                Some(tracing_opentelemetry::layer().with_tracer(tracer))
            },
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    otel_endpoint = %endpoint,
                    "failed to initialize OpenTelemetry OTLP exporters; continuing with local logs"
                );
                None
            },
        }
    } else {
        None
    };

    #[cfg(not(feature = "otel"))]
    if let Some(endpoint) = config.otel_exporter_otlp_endpoint.as_deref() {
        tracing::info!(
            otel_endpoint = %endpoint,
            "OTEL_EXPORTER_OTLP_ENDPOINT set; rebuild with `--features otel` to enable OTLP export"
        );
    }

    let base = tracing_subscriber::registry()
        .with(filter)
        .with(RingBufferLayer);

    match config.log_format {
        LogFormat::Pretty => {
            let fmt_layer = tracing_subscriber::fmt::layer()
                .pretty()
                .with_ansi(true)
                .with_target(true)
                .with_file(true)
                .with_line_number(true)
                .with_span_events(FmtSpan::CLOSE);

            #[cfg(feature = "otel")]
            let _ = base.with(otel_layer).with(fmt_layer).try_init();
            #[cfg(not(feature = "otel"))]
            let _ = base.with(fmt_layer).try_init();
        },
        LogFormat::Compact => {
            let fmt_layer = tracing_subscriber::fmt::layer()
                .compact()
                .with_ansi(true)
                .with_target(true)
                .with_span_events(FmtSpan::CLOSE);

            #[cfg(feature = "otel")]
            let _ = base.with(otel_layer).with(fmt_layer).try_init();
            #[cfg(not(feature = "otel"))]
            let _ = base.with(fmt_layer).try_init();
        },
        LogFormat::Json => {
            let fmt_layer = tracing_subscriber::fmt::layer()
                .json()
                .with_current_span(true)
                .with_span_list(false)
                .with_target(true);

            #[cfg(feature = "otel")]
            let _ = base.with(otel_layer).with(fmt_layer).try_init();
            #[cfg(not(feature = "otel"))]
            let _ = base.with(fmt_layer).try_init();
        },
    }

    guard
}

/// Axum middleware recording request count, latency histogram, in-flight gauge, and dev log line.
pub async fn track_http_metrics(req: Request, next: Next) -> Response {
    let start = Instant::now();
    let method = req.method().as_str().to_owned();
    let matched_path = req
        .extensions()
        .get::<MatchedPath>()
        .map(|m| m.as_str().to_owned());
    // Prevent unbounded Prometheus label cardinality on random 404/scanner paths.
    let metric_path = matched_path
        .clone()
        .unwrap_or_else(|| "unmatched".to_owned());
    let log_path: String =
        matched_path.unwrap_or_else(|| req.uri().path().chars().take(128).collect());

    gauge!("http_requests_in_flight").increment(1.0);
    let response = next.run(req).await;
    gauge!("http_requests_in_flight").decrement(1.0);

    let status = response.status().as_u16();
    let status_str = status.to_string();
    let elapsed = start.elapsed();
    let latency_secs = elapsed.as_secs_f64();
    let latency_ms = latency_secs * 1_000.0;

    counter!(
        "http_requests_total",
        "method" => method.clone(),
        "path" => metric_path.clone(),
        "status" => status_str.clone()
    )
    .increment(1);
    histogram!(
        "http_request_duration_seconds",
        "method" => method.clone(),
        "path" => metric_path,
        "status" => status_str
    )
    .record(latency_secs);

    // Avoid spamming INFO access logs on high-frequency probe/scrape/dashboard poll endpoints.
    let is_quiet_probe = (matches!(
        log_path.as_str(),
        "/metrics"
            | "/health"
            | "/favicon.ico"
            | "/favicon.svg"
            | "/dashboard/stats"
            | "/dashboard/logs"
    ) || log_path.starts_with("/static/"))
        && status < 400;
    if !is_quiet_probe {
        if status >= 500 {
            tracing::error!(
                method = %method,
                path = %log_path,
                status,
                latency_ms = format_args!("{latency_ms:.2}"),
                "http request completed"
            );
        } else if status >= 400 {
            tracing::warn!(
                method = %method,
                path = %log_path,
                status,
                latency_ms = format_args!("{latency_ms:.2}"),
                "http request completed"
            );
        } else {
            tracing::info!(
                method = %method,
                path = %log_path,
                status,
                latency_ms = format_args!("{latency_ms:.2}"),
                "http request completed"
            );
        }
    }

    response
}

/// Snapshot of current process and host resource metrics.
#[derive(Debug, Clone, Copy)]
pub struct RuntimeSnapshot {
    /// Process CPU usage percentage (0..100+ across cores).
    pub cpu_usage_percent: f64,
    /// Process resident set size in bytes.
    pub memory_rss_bytes: u64,
    /// Process virtual memory size in bytes.
    pub memory_virtual_bytes: u64,
    /// Host memory currently in use in bytes.
    pub system_memory_used_bytes: u64,
    /// Host total memory in bytes.
    pub system_memory_total_bytes: u64,
    /// Process uptime in seconds.
    pub uptime_secs: u64,
}

/// Collects a single process/host resource sample and updates Prometheus gauges.
#[must_use]
pub fn record_runtime_snapshot(
    system: &mut System,
    pid: Pid,
    started_at: Instant,
) -> RuntimeSnapshot {
    system.refresh_memory();
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing().with_cpu().with_memory(),
    );

    let (cpu_usage_percent, memory_rss_bytes, memory_virtual_bytes) =
        system.process(pid).map_or((0.0, 0, 0), |proc_info| {
            (
                f64::from(proc_info.cpu_usage()),
                proc_info.memory(),
                proc_info.virtual_memory(),
            )
        });

    let system_memory_used_bytes = system.used_memory();
    let system_memory_total_bytes = system.total_memory();
    let uptime_secs = started_at.elapsed().as_secs();

    gauge!("process_cpu_usage_percent").set(cpu_usage_percent);
    gauge!("process_memory_rss_bytes").set(bytes_to_f64(memory_rss_bytes));
    gauge!("process_memory_virtual_bytes").set(bytes_to_f64(memory_virtual_bytes));
    gauge!("system_memory_used_bytes").set(bytes_to_f64(system_memory_used_bytes));
    gauge!("system_memory_total_bytes").set(bytes_to_f64(system_memory_total_bytes));
    gauge!("process_uptime_seconds").set(u64_to_f64(uptime_secs));

    RuntimeSnapshot {
        cpu_usage_percent,
        memory_rss_bytes,
        memory_virtual_bytes,
        system_memory_used_bytes,
        system_memory_total_bytes,
        uptime_secs,
    }
}

#[allow(clippy::cast_precision_loss)]
const fn bytes_to_f64(bytes: u64) -> f64 {
    bytes as f64
}

#[allow(clippy::cast_precision_loss)]
const fn u64_to_f64(value: u64) -> f64 {
    value as f64
}

/// Spawns a background task refreshing CPU/memory/uptime gauges every 5s and logging
/// a periodic runtime summary when `log_interval_secs > 0`.
#[must_use]
pub fn spawn_runtime_metrics_collector(
    log_interval_secs: u64,
    shutdown: CancellationToken,
) -> JoinHandle<()> {
    let started_at = Instant::now();
    tokio::spawn(async move {
        let mut system = match System::new() {
            Ok(sys) => sys,
            Err(err) => {
                tracing::warn!(error = %err, "failed to initialize sysinfo collector; runtime metrics disabled");
                return;
            },
        };
        let pid = Pid::from_u32(std::process::id());
        // Prime initial CPU reading so the first reported delta is accurate.
        let _ = record_runtime_snapshot(&mut system, pid, started_at);

        let mut scrape_tick = tokio::time::interval(Duration::from_secs(5));
        scrape_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_log = Instant::now();

        loop {
            tokio::select! {
                () = shutdown.cancelled() => {
                    tracing::debug!("runtime metrics collector stopped");
                    break;
                }
                _ = scrape_tick.tick() => {
                    let snap = record_runtime_snapshot(&mut system, pid, started_at);
                    if log_interval_secs > 0
                        && last_log.elapsed() >= Duration::from_secs(log_interval_secs)
                    {
                        last_log = Instant::now();
                        let rss_mb = bytes_to_f64(snap.memory_rss_bytes) / (1024.0 * 1024.0);
                        let vmem_mb = bytes_to_f64(snap.memory_virtual_bytes) / (1024.0 * 1024.0);
                        let sys_pct = if snap.system_memory_total_bytes > 0 {
                            (bytes_to_f64(snap.system_memory_used_bytes)
                                / bytes_to_f64(snap.system_memory_total_bytes))
                                * 100.0
                        } else {
                            0.0
                        };
                        tracing::info!(
                            cpu_pct = format_args!("{:.2}", snap.cpu_usage_percent),
                            rss_mb = format_args!("{rss_mb:.1}"),
                            vmem_mb = format_args!("{vmem_mb:.1}"),
                            sys_mem_pct = format_args!("{sys_pct:.1}"),
                            uptime_secs = snap.uptime_secs,
                            "runtime metrics snapshot"
                        );
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_nonzero_process_memory_snapshot() -> Result<(), sysinfo::Error> {
        let mut system = System::new()?;
        let pid = Pid::from_u32(std::process::id());
        let snap = record_runtime_snapshot(&mut system, pid, Instant::now());
        assert!(snap.memory_rss_bytes > 0);
        assert!(snap.system_memory_total_bytes > 0);
        Ok(())
    }

    #[test]
    fn renders_prometheus_metrics_output() -> Result<(), sysinfo::Error> {
        let _ = init_prometheus_recorder();
        let mut system = System::new()?;
        let pid = Pid::from_u32(std::process::id());
        let _ = record_runtime_snapshot(&mut system, pid, Instant::now());
        let output = render_prometheus_metrics();
        assert!(output.contains("process_memory_rss_bytes"));
        Ok(())
    }
}
