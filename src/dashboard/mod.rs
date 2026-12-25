//! Lightweight Askama + htmx 2 operations dashboard served on `/`.
//!
//! Reads directly from the in-process Prometheus recorder and bounded log ring buffer
//! with zero extra PostgreSQL or Redis queries.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use askama::Template;
use axum::Router;
use axum::extract::{Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use serde::Deserialize;

use crate::AppState;
use crate::error::AppError;
use crate::telemetry::{self, LogEntry};

const CSS_ASSET: &str = include_str!("../../static/dashboard.css");
const JS_ASSET: &str = include_str!("../../static/dashboard.js");
const HTMX_ASSET: &str = include_str!("../../static/htmx.js");
const FAVICON_SVG: &str = include_str!("../../.github/assets/tomato_icon.svg");

#[derive(Debug, Clone, Copy)]
struct RateSample {
    at: Instant,
    total_reqs: u64,
    last_rps: f64,
}

static RATE_STATE: OnceLock<Mutex<Option<RateSample>>> = OnceLock::new();

fn compute_rps(total_reqs: u64) -> f64 {
    let lock = RATE_STATE.get_or_init(|| Mutex::new(None));
    let Ok(mut guard) = lock.lock() else {
        return 0.0;
    };
    let now = Instant::now();
    let rps = guard.map_or(0.0, |prev| {
        let dt = now.duration_since(prev.at).as_secs_f64();
        if dt >= 0.4 && total_reqs >= prev.total_reqs {
            let delta = total_reqs.saturating_sub(prev.total_reqs);
            #[allow(clippy::cast_precision_loss)]
            let rate = (delta as f64) / dt;
            rate
        } else {
            prev.last_rps
        }
    });
    if guard.is_none_or(|prev| now.duration_since(prev.at).as_secs_f64() >= 0.4) {
        *guard = Some(RateSample {
            at: now,
            total_reqs,
            last_rps: rps,
        });
    }
    rps
}

/// Row rendered in the live endpoint benchmark comparison table.
#[derive(Debug, Clone)]
pub struct EndpointRow {
    method: String,
    path: String,
    count: u64,
    avg_ms: String,
    readme_avg: &'static str,
    bar_pct: u32,
    is_fast: bool,
}

#[derive(Template)]
#[template(path = "dashboard_stats.html")]
struct StatsPartialTemplate {
    rps: String,
    avg_ms: String,
    total_reqs: u64,
    in_flight: u64,
    rss_mb: String,
    cpu_pct: String,
    uptime_label: String,
    errors_5xx: u64,
    rate_limited: u64,
    blocked_probes: u64,
    endpoints: Vec<EndpointRow>,
}

#[derive(Template)]
#[template(path = "dashboard_logs.html")]
struct LogsPartialTemplate {
    logs: Vec<LogEntry>,
}

#[derive(Template)]
#[template(path = "dashboard.html")]
struct DashboardTemplate {
    css_ver: &'static str,
    js_ver: &'static str,
    stats_html: String,
    logs_html: String,
}

fn asset_hash(content: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(content.as_bytes());
    hex::encode(digest.get(..4).unwrap_or(&digest))
}

fn css_ver() -> &'static str {
    static V: OnceLock<String> = OnceLock::new();
    V.get_or_init(|| asset_hash(CSS_ASSET))
}

fn js_ver() -> &'static str {
    static V: OnceLock<String> = OnceLock::new();
    V.get_or_init(|| asset_hash(JS_ASSET))
}

#[derive(Debug, Deserialize)]
struct LogsQuery {
    level: Option<String>,
}

fn readme_baseline(method: &str, path: &str) -> (&'static str, Option<f64>) {
    match (method, path) {
        ("GET", "/api/riders/{id}/offers") => ("28.4 ms", Some(28.4)),
        ("POST", "/api/riders/{id}/location") => ("6.0 ms", Some(6.0)),
        ("POST", "/api/riders/{id}/offers/{offer_id}/accept") => ("38.6 ms", Some(38.6)),
        ("POST", "/api/orders/{id}/status") => ("376 ms", Some(376.0)),
        ("POST", "/api/orders") => ("382 ms", Some(382.0)),
        ("POST", "/api/payments/webhook") => ("772 ms", Some(772.0)),
        ("GET", "/api/dispatch/surge") => ("4.1 ms", Some(4.1)),
        ("POST", "/api/support/ask") => ("19.7 ms", Some(19.7)),
        ("GET", "/api/orders/{id}/track") => ("312 ms", Some(312.0)),
        _ => ("—", None),
    }
}

fn extract_labels(line: &str) -> Option<(&str, &str)> {
    let start = line.find('{')?;
    let end = line.rfind('}')?;
    if end <= start {
        return None;
    }
    let labels = line.get(start + 1..end)?;
    let value_str = line.get(end + 1..)?.trim();
    Some((labels, value_str))
}

fn find_label<'a>(labels: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("{key}=\"");
    let idx = labels.find(&needle)?;
    let rest = labels.get(idx + needle.len()..)?;
    let end = rest.find('"')?;
    rest.get(..end)
}

fn parse_gauge(line: &str) -> Option<f64> {
    line.split_whitespace().nth(1)?.parse::<f64>().ok()
}

fn format_uptime(secs: u64) -> String {
    let hrs = secs / 3_600;
    let mins = (secs % 3_600) / 60;
    let s = secs % 60;
    if hrs > 0 {
        format!("{hrs}h {mins}m")
    } else if mins > 0 {
        format!("{mins}m {s}s")
    } else {
        format!("{s}s")
    }
}

#[derive(Default)]
struct MetricsSummary {
    total_reqs: u64,
    errors_5xx: u64,
    rate_limited: u64,
    blocked_probes: u64,
    in_flight: u64,
    rss_bytes: f64,
    cpu_pct: f64,
    uptime_secs: u64,
    overall_sum: f64,
    overall_count: u64,
    sums: HashMap<(String, String), f64>,
    counts: HashMap<(String, String), u64>,
}

fn is_dashboard_path(path: &str) -> bool {
    matches!(
        path,
        "/metrics" | "/dashboard/stats" | "/dashboard/logs" | "unmatched"
    ) || path.starts_with("/static/")
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn parse_metrics_summary(raw: &str) -> MetricsSummary {
    let mut s = MetricsSummary::default();

    for line in raw.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with("http_requests_total{") {
            if let Some((labels, val_s)) = extract_labels(line)
                && let Ok(val) = val_s.parse::<f64>()
            {
                let c = val.max(0.0) as u64;
                let path = find_label(labels, "path").unwrap_or("");
                let status = find_label(labels, "status").unwrap_or("");
                if !matches!(path, "/metrics" | "/dashboard/stats" | "/dashboard/logs") {
                    s.total_reqs = s.total_reqs.saturating_add(c);
                    if status.starts_with('5') {
                        s.errors_5xx = s.errors_5xx.saturating_add(c);
                    } else if status == "429" {
                        s.rate_limited = s.rate_limited.saturating_add(c);
                    }
                }
            }
        } else if line.starts_with("blocked_scanner_probes_total") {
            s.blocked_probes = parse_gauge(line).unwrap_or(0.0).max(0.0) as u64;
        } else if line.starts_with("http_requests_in_flight") {
            s.in_flight = parse_gauge(line).unwrap_or(0.0).max(0.0) as u64;
        } else if line.starts_with("process_memory_rss_bytes") {
            s.rss_bytes = parse_gauge(line).unwrap_or(0.0);
        } else if line.starts_with("process_cpu_usage_percent") {
            s.cpu_pct = parse_gauge(line).unwrap_or(0.0);
        } else if line.starts_with("process_uptime_seconds") {
            s.uptime_secs = parse_gauge(line).unwrap_or(0.0).max(0.0) as u64;
        } else if line.starts_with("http_request_duration_seconds_sum{") {
            if let Some((labels, val_s)) = extract_labels(line)
                && let (Some(method), Some(path), Ok(val)) = (
                    find_label(labels, "method"),
                    find_label(labels, "path"),
                    val_s.parse::<f64>(),
                )
                && !is_dashboard_path(path)
            {
                *s.sums
                    .entry((method.to_owned(), path.to_owned()))
                    .or_insert(0.0) += val;
                s.overall_sum += val;
            }
        } else if line.starts_with("http_request_duration_seconds_count{")
            && let Some((labels, val_s)) = extract_labels(line)
            && let (Some(method), Some(path), Ok(val)) = (
                find_label(labels, "method"),
                find_label(labels, "path"),
                val_s.parse::<f64>(),
            )
            && !is_dashboard_path(path)
        {
            let c = val.max(0.0) as u64;
            *s.counts
                .entry((method.to_owned(), path.to_owned()))
                .or_insert(0) += c;
            s.overall_count = s.overall_count.saturating_add(c);
        }
    }

    s
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn build_stats_template() -> StatsPartialTemplate {
    let raw = telemetry::render_prometheus_metrics();
    let s = parse_metrics_summary(&raw);
    let rps = compute_rps(s.total_reqs);
    let avg_ms = if s.overall_count > 0 {
        (s.overall_sum / (s.overall_count as f64)) * 1_000.0
    } else {
        0.0
    };

    let mut endpoints: Vec<EndpointRow> = s
        .counts
        .into_iter()
        .map(|((method, path), count)| {
            let sum = s
                .sums
                .get(&(method.clone(), path.clone()))
                .copied()
                .unwrap_or(0.0);
            let ep_avg_ms = if count > 0 {
                (sum / (count as f64)) * 1_000.0
            } else {
                0.0
            };
            let (readme_avg, baseline_ms) = readme_baseline(&method, &path);
            let is_fast = baseline_ms.map_or(ep_avg_ms <= 10.0, |b| ep_avg_ms <= b);
            // Log10 scale matching README endpoint benchmark SVG bars (0.1ms .. 1000ms).
            let norm = ((ep_avg_ms.max(0.1)).log10() + 1.0) / 4.0;
            let bar_pct = (norm.clamp(0.06, 1.0) * 100.0).round() as u32;
            EndpointRow {
                method,
                path,
                count,
                avg_ms: format!("{ep_avg_ms:.2}"),
                readme_avg,
                bar_pct,
                is_fast,
            }
        })
        .collect();

    endpoints.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.path.cmp(&b.path)));
    endpoints.truncate(12);

    StatsPartialTemplate {
        rps: format!("{rps:.1}"),
        avg_ms: format!("{avg_ms:.2}"),
        total_reqs: s.total_reqs,
        in_flight: s.in_flight,
        rss_mb: format!("{:.1}", s.rss_bytes / (1024.0 * 1024.0)),
        cpu_pct: format!("{:.1}", s.cpu_pct),
        uptime_label: format_uptime(s.uptime_secs),
        errors_5xx: s.errors_5xx,
        rate_limited: s.rate_limited,
        blocked_probes: s.blocked_probes,
        endpoints,
    }
}

fn no_store_html(html: String) -> Response {
    let mut resp = Html(html).into_response();
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, max-age=0"),
    );
    resp
}

fn static_response(content_type: &'static str, body: &'static str) -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "public, max-age=86400, immutable"),
        ],
        body,
    )
        .into_response()
}

async fn dashboard_page(State(_state): State<AppState>) -> Result<Response, AppError> {
    let stats_html = build_stats_template()
        .render()
        .map_err(AppError::internal)?;
    let logs_html = LogsPartialTemplate {
        logs: telemetry::recent_logs(None, 60),
    }
    .render()
    .map_err(AppError::internal)?;

    let page = DashboardTemplate {
        css_ver: css_ver(),
        js_ver: js_ver(),
        stats_html,
        logs_html,
    }
    .render()
    .map_err(AppError::internal)?;

    Ok(no_store_html(page))
}

async fn dashboard_stats() -> Result<Response, AppError> {
    let html = build_stats_template()
        .render()
        .map_err(AppError::internal)?;
    Ok(no_store_html(html))
}

async fn dashboard_logs(Query(query): Query<LogsQuery>) -> Result<Response, AppError> {
    let logs = telemetry::recent_logs(query.level.as_deref(), 60);
    let html = LogsPartialTemplate { logs }
        .render()
        .map_err(AppError::internal)?;
    Ok(no_store_html(html))
}

async fn favicon() -> Response {
    static_response("image/svg+xml; charset=utf-8", FAVICON_SVG)
}

async fn css_asset() -> Response {
    static_response("text/css; charset=utf-8", CSS_ASSET)
}

async fn js_asset() -> Response {
    static_response("application/javascript; charset=utf-8", JS_ASSET)
}

async fn htmx_asset() -> Response {
    static_response("application/javascript; charset=utf-8", HTMX_ASSET)
}

/// Registers the `/` Askama + htmx 2 operations dashboard and its static assets.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(dashboard_page))
        .route("/favicon.svg", get(favicon))
        .route("/favicon.ico", get(favicon))
        .route("/dashboard/stats", get(dashboard_stats))
        .route("/dashboard/logs", get(dashboard_logs))
        .route("/static/dashboard.css", get(css_asset))
        .route("/static/dashboard.js", get(js_asset))
        .route("/static/htmx.js", get(htmx_asset))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_uptime_compactly() {
        assert_eq!(format_uptime(12), "12s");
        assert_eq!(format_uptime(125), "2m 5s");
        assert_eq!(format_uptime(3_665), "1h 1m");
    }

    #[test]
    fn renders_dashboard_templates_cleanly() -> Result<(), askama::Error> {
        let stats_html = build_stats_template().render()?;
        let logs_html = LogsPartialTemplate {
            logs: vec![LogEntry {
                seq: 1,
                timestamp: "12:00:00.000".to_owned(),
                level: "INFO",
                target: "tomato::test".to_owned(),
                message: "<script>alert(1)</script>".to_owned(),
                fields: "status=200".to_owned(),
            }],
        }
        .render()?;
        // Ensure Askama auto-escapes untrusted log text.
        assert!(!logs_html.contains("<script>"));
        assert!(logs_html.contains("&#60;script&#62;") || logs_html.contains("&lt;script&gt;"));

        let page = DashboardTemplate {
            css_ver: "test",
            js_ver: "test",
            stats_html,
            logs_html,
        }
        .render()?;
        assert!(page.contains("Tomato Live"));
        assert!(page.contains("/static/htmx.js"));
        Ok(())
    }
}
