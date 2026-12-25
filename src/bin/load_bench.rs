//! k6-style HTTP ramp load benchmark CLI for Tomato Live written in pure Rust.
//!
//! Supports ramping virtual users (VUs), mixed read/write/geo scenarios,
//! `min`/`avg`/`p50`/`p90`/`p95`/`p99`/`max` latency reporting, JSON output,
//! and pass/fail SLA threshold assertions (`--p95-ms`, `--max-error-rate`).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::Parser;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Mutex;
use tomato::config::DEFAULT_PAYMENT_WEBHOOK_SECRET;
use tomato::payments::compute_hmac_hex;
use uuid::Uuid;

#[derive(Debug, Parser)]
#[command(
    name = "load_bench",
    version,
    about = "k6-style HTTP ramp load benchmark with latency percentiles and SLA thresholds"
)]
struct Args {
    /// Target API base URL.
    #[arg(long, default_value = "http://127.0.0.1:8080")]
    base_url: String,
    /// Peak concurrent virtual users (VUs).
    #[arg(long, default_value_t = 50)]
    vus: usize,
    /// Total test duration in seconds (including ramp-up).
    #[arg(long, default_value_t = 30)]
    duration_secs: u64,
    /// Linear ramp-up duration in seconds before holding peak VUs.
    #[arg(long, default_value_t = 5)]
    ramp_secs: u64,
    /// Payment webhook HMAC secret (used with `--write-orders`).
    #[arg(long, default_value = DEFAULT_PAYMENT_WEBHOOK_SECRET)]
    webhook_secret: String,
    /// Include full order creation + signed payment webhook writes in VU mix.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    write_orders: bool,
    /// SLA threshold: maximum allowed overall `p95` latency in milliseconds.
    #[arg(long, default_value_t = 250.0)]
    p95_ms: f64,
    /// SLA threshold: maximum allowed error rate (`0.0..=1.0`).
    #[arg(long, default_value_t = 0.01)]
    max_error_rate: f64,
    /// Emit JSON summary instead of human-readable log summary.
    #[arg(long, default_value_t = false)]
    json: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct SeedResponse {
    riders: Vec<SeededActor>,
    restaurants: Vec<SeededActor>,
    customers: Vec<SeededActor>,
}

#[derive(Debug, Clone, Deserialize)]
struct SeededActor {
    id: Uuid,
    token: String,
}

#[derive(Debug, Default)]
struct BenchStats {
    total: AtomicU64,
    ok: AtomicU64,
    errors: AtomicU64,
    rate_limited: AtomicU64,
    samples_us: Mutex<Vec<u64>>,
}

#[derive(Debug, Serialize)]
struct BenchSummary {
    vus: usize,
    duration_secs: f64,
    total_reqs: u64,
    ok_reqs: u64,
    error_reqs: u64,
    rate_limited_reqs: u64,
    rps: f64,
    error_rate: f64,
    failure_rate: f64,
    min_ms: f64,
    avg_ms: f64,
    p50_ms: f64,
    p90_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    max_ms: f64,
    passed_sla: bool,
}

#[allow(clippy::cast_precision_loss)]
fn summarize_latencies_ms(mut samples_us: Vec<u64>) -> (f64, f64, f64, f64, f64, f64, f64) {
    if samples_us.is_empty() {
        return (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
    }
    samples_us.sort_unstable();
    let len = samples_us.len();
    let min_ms = samples_us.first().copied().unwrap_or(0) as f64 / 1_000.0;
    let max_ms = samples_us.last().copied().unwrap_or(0) as f64 / 1_000.0;
    let sum: u128 = samples_us.iter().map(|&v| u128::from(v)).sum();
    let avg_ms = (sum as f64 / len as f64) / 1_000.0;

    let pct = |p: usize| -> f64 {
        let idx = (len.saturating_mul(p)).div_ceil(100).saturating_sub(1);
        samples_us
            .get(idx.min(len.saturating_sub(1)))
            .copied()
            .unwrap_or(0) as f64
            / 1_000.0
    };

    (min_ms, avg_ms, pct(50), pct(90), pct(95), pct(99), max_ms)
}

#[allow(clippy::cast_precision_loss)]
fn evaluate_sla(
    total_reqs: u64,
    error_reqs: u64,
    rate_limited_reqs: u64,
    p95_ms: f64,
    p95_limit_ms: f64,
    max_error_rate: f64,
) -> (f64, f64, bool) {
    let error_rate = if total_reqs > 0 {
        error_reqs as f64 / total_reqs as f64
    } else {
        1.0
    };
    let failure_rate = if total_reqs > 0 {
        error_reqs.saturating_add(rate_limited_reqs) as f64 / total_reqs as f64
    } else {
        1.0
    };
    let passed_sla = total_reqs > 0 && p95_ms <= p95_limit_ms && failure_rate <= max_error_rate;
    (error_rate, failure_rate, passed_sla)
}

fn unix_now_secs() -> i64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    i64::try_from(secs).unwrap_or(i64::MAX)
}

async fn record_sample(stats: &BenchStats, elapsed: Duration, code: Option<reqwest::StatusCode>) {
    stats.total.fetch_add(1, Ordering::Relaxed);
    match code {
        Some(s) if s.is_success() => {
            stats.ok.fetch_add(1, Ordering::Relaxed);
        },
        Some(reqwest::StatusCode::TOO_MANY_REQUESTS) => {
            stats.rate_limited.fetch_add(1, Ordering::Relaxed);
        },
        _ => {
            stats.errors.fetch_add(1, Ordering::Relaxed);
        },
    }
    let us = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
    stats.samples_us.lock().await.push(us);
}

#[allow(clippy::too_many_arguments)]
async fn run_vu_iteration(
    client: &reqwest::Client,
    base_url: &str,
    webhook_secret: &str,
    rider: &SeededActor,
    customer: &SeededActor,
    restaurant: &SeededActor,
    write_orders: bool,
    step: usize,
    stats: &BenchStats,
) {
    match step % 10 {
        // 50%: hot read path — poll active rider offers.
        0..=4 => {
            let t0 = Instant::now();
            let res = client
                .get(format!("{base_url}/api/riders/{}/offers", rider.id))
                .bearer_auth(&rider.token)
                .send()
                .await;
            record_sample(stats, t0.elapsed(), res.ok().map(|r| r.status())).await;
        },
        // 20%: geo pipeline write — rider GPS ping (Redis only).
        5..=6 => {
            let t0 = Instant::now();
            let res = client
                .post(format!("{base_url}/api/riders/{}/location", rider.id))
                .bearer_auth(&rider.token)
                .json(&json!({ "lat": 12.972, "lng": 77.595, "speed_kmh": 24.0 }))
                .send()
                .await;
            record_sample(stats, t0.elapsed(), res.ok().map(|r| r.status())).await;
        },
        // 20%: surge telemetry + health check.
        7 => {
            let t0 = Instant::now();
            let res = client
                .get(format!("{base_url}/api/dispatch/surge"))
                .send()
                .await;
            record_sample(stats, t0.elapsed(), res.ok().map(|r| r.status())).await;
        },
        8 => {
            let t0 = Instant::now();
            let res = client.get(format!("{base_url}/health")).send().await;
            record_sample(stats, t0.elapsed(), res.ok().map(|r| r.status())).await;
        },
        // 10%: write path — idempotent order creation + optional signed payment webhook.
        _ if write_orders => {
            let idem = format!("k6-{}", Uuid::new_v4());
            let t0 = Instant::now();
            let create = client
                .post(format!("{base_url}/api/orders"))
                .bearer_auth(&customer.token)
                .header("Idempotency-Key", idem)
                .json(&json!({
                    "restaurant_id": restaurant.id,
                    "items": [{ "name": "Load Test Roll", "price": 10.0, "qty": 1 }]
                }))
                .send()
                .await;
            let Ok(resp) = create else {
                record_sample(stats, t0.elapsed(), None).await;
                return;
            };
            let st = resp.status();
            if !st.is_success() {
                record_sample(stats, t0.elapsed(), Some(st)).await;
                return;
            }
            let Ok(body) = resp.json::<serde_json::Value>().await else {
                record_sample(stats, t0.elapsed(), None).await;
                return;
            };
            let Some(oid) = body
                .get("id")
                .and_then(serde_json::Value::as_str)
                .filter(|id| !id.trim().is_empty())
            else {
                record_sample(stats, t0.elapsed(), None).await;
                return;
            };
            record_sample(stats, t0.elapsed(), Some(st)).await;
            if let Ok(bytes) = serde_json::to_vec(&json!({
                "id": format!("k6_evt_{}", Uuid::new_v4()),
                "type": "payment.succeeded",
                "data": { "order_id": oid, "amount": 10.0 }
            })) {
                let ts = unix_now_secs();
                if let Ok(sig) = compute_hmac_hex(webhook_secret, ts, &bytes) {
                    let tw = Instant::now();
                    let wh = client
                        .post(format!("{base_url}/api/payments/webhook"))
                        .header("X-Signature", format!("t={ts},v1={sig}"))
                        .header("Content-Type", "application/json")
                        .body(bytes)
                        .send()
                        .await;
                    record_sample(stats, tw.elapsed(), wh.ok().map(|r| r.status())).await;
                }
            }
        },
        _ => {
            let t0 = Instant::now();
            let res = client
                .get(format!("{base_url}/api/riders/{}/offers", rider.id))
                .bearer_auth(&rider.token)
                .send()
                .await;
            record_sample(stats, t0.elapsed(), res.ok().map(|r| r.status())).await;
        },
    }
}

#[tokio::main]
#[allow(clippy::too_many_lines, clippy::cast_precision_loss)]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_target(false)
        .init();
    let args = Args::parse();
    let base_url = args.base_url.trim_end_matches('/').to_owned();
    let vus = args.vus.max(1);
    let actor_count = vus.min(500);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;

    let seed: SeedResponse = client
        .post(format!("{base_url}/api/eval/actors"))
        .json(&json!({
            "riders": actor_count,
            "restaurants": actor_count.clamp(1, 20),
            "customers": actor_count,
            "near": { "lat": 12.9716, "lng": 77.5946 },
            "rider_capacity": 2
        }))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    let stats = Arc::new(BenchStats::default());
    let started = Instant::now();
    let end = started + Duration::from_secs(args.duration_secs);
    let ramp = Duration::from_secs(args.ramp_secs.min(args.duration_secs));

    let mut handles = Vec::with_capacity(vus);
    for vu_idx in 0..vus {
        let Some(rider) = seed.riders.get(vu_idx % seed.riders.len()).cloned() else {
            continue;
        };
        let Some(cust) = seed.customers.get(vu_idx % seed.customers.len()).cloned() else {
            continue;
        };
        let Some(rest) = seed
            .restaurants
            .get(vu_idx % seed.restaurants.len())
            .cloned()
        else {
            continue;
        };
        let delay = if vus > 1 && !ramp.is_zero() {
            ramp.mul_f64(vu_idx as f64 / (vus - 1) as f64)
        } else {
            Duration::ZERO
        };
        let c = client.clone();
        let url = base_url.clone();
        let secret = args.webhook_secret.clone();
        let st = Arc::clone(&stats);
        let write_orders = args.write_orders;
        handles.push(tokio::spawn(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let mut step = vu_idx;
            while Instant::now() < end {
                run_vu_iteration(
                    &c,
                    &url,
                    &secret,
                    &rider,
                    &cust,
                    &rest,
                    write_orders,
                    step,
                    &st,
                )
                .await;
                step = step.wrapping_add(1);
                // Pace individual VU loops slightly under per-actor rate limits.
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }));
    }

    for h in handles {
        let _ = h.await;
    }

    let elapsed_secs = started.elapsed().as_secs_f64().max(0.001);
    let total_reqs = stats.total.load(Ordering::Relaxed);
    let ok_reqs = stats.ok.load(Ordering::Relaxed);
    let error_reqs = stats.errors.load(Ordering::Relaxed);
    let rate_limited_reqs = stats.rate_limited.load(Ordering::Relaxed);
    let samples = std::mem::take(&mut *stats.samples_us.lock().await);
    let (min_ms, avg_ms, p50_ms, p90_ms, p95_ms, p99_ms, max_ms) = summarize_latencies_ms(samples);
    let (error_rate, failure_rate, passed_sla) = evaluate_sla(
        total_reqs,
        error_reqs,
        rate_limited_reqs,
        p95_ms,
        args.p95_ms,
        args.max_error_rate,
    );
    let rps = total_reqs as f64 / elapsed_secs;

    let summary = BenchSummary {
        vus,
        duration_secs: elapsed_secs,
        total_reqs,
        ok_reqs,
        error_reqs,
        rate_limited_reqs,
        rps,
        error_rate,
        failure_rate,
        min_ms,
        avg_ms,
        p50_ms,
        p90_ms,
        p95_ms,
        p99_ms,
        max_ms,
        passed_sla,
    };

    if args.json {
        use std::io::Write as _;
        let mut out = std::io::stdout().lock();
        writeln!(out, "{}", serde_json::to_string(&summary)?)?;
        out.flush()?;
    } else {
        tracing::info!(
            vus,
            duration_s = format_args!("{elapsed_secs:.2}"),
            total_reqs,
            ok_reqs,
            error_reqs,
            rate_limited_reqs,
            rps = format_args!("{rps:.1}"),
            error_rate = format_args!("{error_rate:.4}"),
            failure_rate = format_args!("{failure_rate:.4}"),
            min_ms = format_args!("{min_ms:.2}"),
            avg_ms = format_args!("{avg_ms:.2}"),
            p50_ms = format_args!("{p50_ms:.2}"),
            p90_ms = format_args!("{p90_ms:.2}"),
            p95_ms = format_args!("{p95_ms:.2}"),
            p99_ms = format_args!("{p99_ms:.2}"),
            max_ms = format_args!("{max_ms:.2}"),
            passed_sla,
            "load_bench complete"
        );
    }

    if !passed_sla {
        return Err(format!(
            "SLA threshold failed: p95_ms={p95_ms:.2} (limit {:.2}), failure_rate={failure_rate:.4} (errors={error_reqs}, rate_limited={rate_limited_reqs}, limit {:.4})",
            args.p95_ms, args.max_error_rate
        )
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

    fn spawn_mock_server(
        order_status: &'static str,
        order_body: &'static str,
    ) -> Result<(String, Arc<AtomicU64>), std::io::Error> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let order_hits = Arc::new(AtomicU64::new(0));
        let hits = Arc::clone(&order_hits);
        let seed_body = format!(
            r#"{{"riders":[{{"id":"{}","token":"t"}}],"restaurants":[{{"id":"{}","token":"t"}}],"customers":[{{"id":"{}","token":"t"}}]}}"#,
            Uuid::nil(),
            Uuid::nil(),
            Uuid::nil()
        );

        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0_u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let (status, body) = if first_line.starts_with("POST /api/eval/actors") {
                    ("200 OK", seed_body.as_str())
                } else if first_line.starts_with("POST /api/orders") {
                    hits.fetch_add(1, Ordering::Relaxed);
                    (order_status, order_body)
                } else {
                    ("200 OK", "{}")
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        Ok((format!("http://{addr}"), order_hits))
    }

    #[test]
    fn summarize_latencies_computes_expected_percentiles() {
        let (min_ms, avg_ms, p50_ms, p90_ms, p95_ms, p99_ms, max_ms) =
            summarize_latencies_ms((1..=100).map(|v| v * 1_000).collect());
        assert!((min_ms - 1.0).abs() < f64::EPSILON);
        assert!((avg_ms - 50.5).abs() < f64::EPSILON);
        assert!((p50_ms - 50.0).abs() < f64::EPSILON);
        assert!((p90_ms - 90.0).abs() < f64::EPSILON);
        assert!((p95_ms - 95.0).abs() < f64::EPSILON);
        assert!((p99_ms - 99.0).abs() < f64::EPSILON);
        assert!((max_ms - 100.0).abs() < f64::EPSILON);
    }

    #[test]
    fn summarize_latencies_handles_empty_input() {
        assert_eq!(
            summarize_latencies_ms(Vec::new()),
            (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0)
        );
    }

    #[test]
    fn write_orders_flag_accepts_explicit_false_and_defaults_true() -> TestResult {
        let default_args = Args::try_parse_from(["load_bench"])?;
        assert!(default_args.write_orders);

        let disabled_args = Args::try_parse_from(["load_bench", "--write-orders=false"])?;
        assert!(!disabled_args.write_orders);

        let enabled_args = Args::try_parse_from(["load_bench", "--write-orders=true"])?;
        assert!(enabled_args.write_orders);
        Ok(())
    }

    #[test]
    fn evaluate_sla_fails_when_throttled_requests_exceed_threshold() {
        let (err_rate, fail_rate, passed) = evaluate_sla(7_557, 0, 387, 11.34, 250.0, 0.01);
        assert!((err_rate - 0.0).abs() < f64::EPSILON);
        assert!(fail_rate > 0.05);
        assert!(!passed);

        let (_, ok_fail_rate, ok_passed) = evaluate_sla(1_000, 0, 5, 10.0, 250.0, 0.01);
        assert!((ok_fail_rate - 0.005).abs() < f64::EPSILON);
        assert!(ok_passed);
    }

    #[tokio::test]
    async fn order_create_invalid_or_missing_id_counts_as_single_error() -> TestResult {
        let client = reqwest::Client::new();
        let actor = SeededActor {
            id: Uuid::nil(),
            token: "t".to_owned(),
        };

        for bad_body in ["{truncated", r#"{"status":"PLACED"}"#, r#"{"id":"   "}"#] {
            let (base_url, _) = spawn_mock_server("201 Created", bad_body)?;
            let stats = BenchStats::default();
            run_vu_iteration(
                &client,
                &base_url,
                DEFAULT_PAYMENT_WEBHOOK_SECRET,
                &actor,
                &actor,
                &actor,
                true,
                9, // write path
                &stats,
            )
            .await;
            assert_eq!(stats.total.load(Ordering::Relaxed), 1, "body={bad_body}");
            assert_eq!(stats.ok.load(Ordering::Relaxed), 0, "body={bad_body}");
            assert_eq!(stats.errors.load(Ordering::Relaxed), 1, "body={bad_body}");
        }
        Ok(())
    }
}
