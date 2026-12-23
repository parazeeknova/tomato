//! Concurrency simulator CLI (`simulate`) for stress-testing Tomato Live end-to-end.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::Parser;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tomato::config::DEFAULT_PAYMENT_WEBHOOK_SECRET;
use tomato::payments::compute_hmac_hex;
use uuid::Uuid;

#[derive(Debug, Parser)]
#[command(
    name = "simulate",
    version,
    about = "Tomato Live concurrency simulator (100 riders / 300 orders)"
)]
struct Args {
    /// Target API base URL.
    #[arg(long, default_value = "http://localhost:8080")]
    base_url: String,
    /// Number of simulated riders.
    #[arg(long, default_value_t = 100)]
    riders: usize,
    /// Number of simulated orders.
    #[arg(long, default_value_t = 300)]
    orders: usize,
    /// Simulation duration ceiling in seconds.
    #[arg(long, default_value_t = 120)]
    duration_secs: u64,
    /// Payment webhook HMAC secret.
    #[arg(long, default_value = DEFAULT_PAYMENT_WEBHOOK_SECRET)]
    webhook_secret: String,
    /// Fraction of dispatch offers intentionally ignored to exercise timeouts (`0.0..=0.5`).
    #[arg(long, default_value_t = 0.15)]
    drop_rate: f64,
}

#[derive(Debug, Clone, Deserialize)]
struct SeedResponse {
    riders: Vec<SeededRider>,
    restaurants: Vec<SeededActor>,
    customers: Vec<SeededActor>,
}

#[derive(Debug, Clone, Deserialize)]
struct SeededRider {
    id: Uuid,
    token: String,
    #[allow(dead_code)]
    capacity: i32,
}

#[derive(Debug, Clone, Deserialize)]
struct SeededActor {
    id: Uuid,
    token: String,
}

#[derive(Debug, Default)]
struct SimStats {
    orders_placed: AtomicUsize,
    orders_ready: AtomicUsize,
    offers_accepted: AtomicUsize,
    offers_dropped: AtomicUsize,
    orders_delivered: AtomicUsize,
    sse_events_received: AtomicUsize,
    failures: AtomicUsize,
    dispatch_latencies_ms: Mutex<Vec<u64>>,
}

/// Computes percentile (`0..=100`) from a slice of latency samples (ms).
#[must_use]
fn percentile_ms(samples: &[u64], pct: usize) -> u64 {
    if samples.is_empty() {
        return 0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let idx = ((sorted.len() - 1) * pct) / 100;
    sorted.get(idx).copied().unwrap_or(0)
}

fn unix_now_secs() -> i64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    i64::try_from(secs).unwrap_or(i64::MAX)
}

async fn place_pay_ready_order(
    client: &reqwest::Client,
    base_url: &str,
    webhook_secret: &str,
    customer: &SeededActor,
    restaurant: &SeededActor,
    stats: &SimStats,
) -> Option<(Uuid, Instant)> {
    let idem_key = format!("sim-{}", Uuid::new_v4());
    let create_resp = client
        .post(format!("{base_url}/api/orders"))
        .bearer_auth(&customer.token)
        .header("Idempotency-Key", idem_key)
        .json(&json!({
            "restaurant_id": restaurant.id,
            "items": [{ "name": "Sim Pizza", "price": 12.0, "qty": 1 }]
        }))
        .send()
        .await
        .ok()?;
    if !create_resp.status().is_success() {
        stats.failures.fetch_add(1, Ordering::Relaxed);
        return None;
    }
    let created: Value = create_resp.json().await.ok()?;
    let order_id = Uuid::parse_str(created.get("id")?.as_str()?).ok()?;
    stats.orders_placed.fetch_add(1, Ordering::Relaxed);

    let wh_bytes = serde_json::to_vec(&json!({
        "id": format!("sim_evt_{}", Uuid::new_v4()),
        "type": "payment.succeeded",
        "data": { "order_id": order_id, "amount": 12.0 }
    }))
    .ok()?;
    let ts = unix_now_secs();
    let v1 = compute_hmac_hex(webhook_secret, ts, &wh_bytes).ok()?;
    let wh_resp = client
        .post(format!("{base_url}/api/payments/webhook"))
        .header("X-Signature", format!("t={ts},v1={v1}"))
        .header("Content-Type", "application/json")
        .body(wh_bytes)
        .send()
        .await
        .ok()?;
    if !wh_resp.status().is_success() {
        stats.failures.fetch_add(1, Ordering::Relaxed);
        return None;
    }

    let ready_resp = client
        .post(format!("{base_url}/api/orders/{order_id}/status"))
        .bearer_auth(&restaurant.token)
        .json(&json!({ "status": "READY" }))
        .send()
        .await
        .ok()?;
    if !ready_resp.status().is_success() {
        stats.failures.fetch_add(1, Ordering::Relaxed);
        return None;
    }
    stats.orders_ready.fetch_add(1, Ordering::Relaxed);
    Some((order_id, Instant::now()))
}

#[allow(clippy::too_many_arguments)]
async fn run_rider_loop(
    client: reqwest::Client,
    base_url: String,
    rider: SeededRider,
    drop_rate: f64,
    ready_times: Arc<Mutex<std::collections::HashMap<Uuid, Instant>>>,
    stats: Arc<SimStats>,
    orders_done: Arc<std::sync::atomic::AtomicBool>,
    deadline: Instant,
) {
    let mut dropped_seen = std::collections::HashSet::new();
    while Instant::now() < deadline {
        let offers_resp = client
            .get(format!("{base_url}/api/riders/{}/offers", rider.id))
            .bearer_auth(&rider.token)
            .send()
            .await;

        let Ok(resp) = offers_resp else {
            tokio::time::sleep(Duration::from_millis(250)).await;
            continue;
        };
        if !resp.status().is_success() {
            tokio::time::sleep(Duration::from_millis(250)).await;
            continue;
        }
        let Ok(body) = resp.json::<Value>().await else {
            continue;
        };
        let Some(offers) = body.get("offers").and_then(Value::as_array) else {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        };

        for offer in offers {
            let (Some(offer_str), Some(order_str)) = (
                offer.get("offer_id").and_then(Value::as_str),
                offer.get("order_id").and_then(Value::as_str),
            ) else {
                continue;
            };
            let (Ok(offer_id), Ok(order_id)) =
                (Uuid::parse_str(offer_str), Uuid::parse_str(order_str))
            else {
                continue;
            };
            if dropped_seen.contains(&offer_id) {
                continue;
            }
            if rand::random_range(0.0..1.0) < drop_rate {
                dropped_seen.insert(offer_id);
                stats.offers_dropped.fetch_add(1, Ordering::Relaxed);
                continue;
            }

            let Ok(accept) = client
                .post(format!(
                    "{base_url}/api/riders/{}/offers/{offer_id}/accept",
                    rider.id
                ))
                .bearer_auth(&rider.token)
                .send()
                .await
            else {
                continue;
            };
            if !accept.status().is_success() {
                continue;
            }
            stats.offers_accepted.fetch_add(1, Ordering::Relaxed);

            let maybe_ready = ready_times.lock().await.remove(&order_id);
            if let Some(t0) = maybe_ready {
                let ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX);
                stats.dispatch_latencies_ms.lock().await.push(ms);
            }

            let _ = client
                .post(format!("{base_url}/api/riders/{}/location", rider.id))
                .bearer_auth(&rider.token)
                .json(&json!({ "lat": 12.974, "lng": 77.596, "speed_kmh": 24.0 }))
                .send()
                .await;

            let picked = client
                .post(format!("{base_url}/api/orders/{order_id}/status"))
                .bearer_auth(&rider.token)
                .json(&json!({ "status": "PICKED_UP" }))
                .send()
                .await;
            if !picked.is_ok_and(|r| r.status().is_success()) {
                stats.failures.fetch_add(1, Ordering::Relaxed);
                continue;
            }

            let delivered = client
                .post(format!("{base_url}/api/orders/{order_id}/status"))
                .bearer_auth(&rider.token)
                .json(&json!({ "status": "DELIVERED" }))
                .send()
                .await;
            if delivered.is_ok_and(|r| r.status().is_success()) {
                stats.orders_delivered.fetch_add(1, Ordering::Relaxed);
            } else {
                stats.failures.fetch_add(1, Ordering::Relaxed);
            }
        }

        if orders_done.load(Ordering::Acquire)
            && stats.orders_delivered.load(Ordering::Relaxed)
                >= stats.orders_ready.load(Ordering::Relaxed)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
}

async fn sample_sse_stream(
    client: reqwest::Client,
    url: String,
    stats: Arc<SimStats>,
    timeout: Duration,
) {
    let Ok(Ok(mut resp)) = tokio::time::timeout(timeout, client.get(&url).send()).await else {
        return;
    };
    if !resp.status().is_success() {
        return;
    }
    if let Ok(Ok(Some(_chunk))) = tokio::time::timeout(timeout, resp.chunk()).await {
        stats.sse_events_received.fetch_add(1, Ordering::Relaxed);
    }
}

#[tokio::main]
#[allow(clippy::too_many_lines)]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    tracing_subscriber::fmt().with_target(false).init();
    let args = Args::parse();
    let base_url = args.base_url.trim_end_matches('/').to_owned();
    let drop_rate = args.drop_rate.clamp(0.0, 0.5);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;

    let restaurants_count = (args.orders / 15).clamp(1, 20);
    let customers_count = args.orders.clamp(1, 500);
    let seed: SeedResponse = client
        .post(format!("{base_url}/api/eval/actors"))
        .json(&json!({
            "riders": args.riders,
            "restaurants": restaurants_count,
            "customers": customers_count,
            "near": { "lat": 12.9716, "lng": 77.5946 },
            "rider_capacity": 2
        }))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    let stats = Arc::new(SimStats::default());
    let ready_times = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let orders_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let deadline = Instant::now() + Duration::from_secs(args.duration_secs);
    let sample_customer = seed.customers.first().cloned();

    tracing::info!(
        base_url = %base_url,
        riders = seed.riders.len(),
        restaurants = seed.restaurants.len(),
        customers = seed.customers.len(),
        target_orders = args.orders,
        drop_rate,
        "simulator actors seeded; launching workload"
    );

    let mut order_handles = Vec::with_capacity(args.orders);
    let sample_order_id = Arc::new(Mutex::new(None));
    for idx in 0..args.orders {
        let Some(cust) = seed.customers.get(idx % seed.customers.len()).cloned() else {
            continue;
        };
        let Some(rest) = seed.restaurants.get(idx % seed.restaurants.len()).cloned() else {
            continue;
        };
        let c = client.clone();
        let url = base_url.clone();
        let secret = args.webhook_secret.clone();
        let st = Arc::clone(&stats);
        let rt = Arc::clone(&ready_times);
        let sample_slot = Arc::clone(&sample_order_id);
        order_handles.push(tokio::spawn(async move {
            if let Some((order_id, t_ready)) =
                place_pay_ready_order(&c, &url, &secret, &cust, &rest, &st).await
            {
                rt.lock().await.insert(order_id, t_ready);
                if idx == 0 {
                    *sample_slot.lock().await = Some(order_id);
                }
                if idx < 5 {
                    let sse_url = format!("{url}/api/orders/{order_id}/track?token={}", cust.token);
                    tokio::spawn(sample_sse_stream(c, sse_url, st, Duration::from_secs(3)));
                }
            }
        }));
    }

    let mut rider_handles = Vec::with_capacity(seed.riders.len());
    for rider in seed.riders {
        rider_handles.push(tokio::spawn(run_rider_loop(
            client.clone(),
            base_url.clone(),
            rider,
            drop_rate,
            Arc::clone(&ready_times),
            Arc::clone(&stats),
            Arc::clone(&orders_done),
            deadline,
        )));
    }

    for h in order_handles {
        let _ = h.await;
    }
    orders_done.store(true, Ordering::Release);

    // Probe surge telemetry and grounded AI support mid-simulation.
    let surge_ok = client
        .get(format!("{base_url}/api/dispatch/surge"))
        .send()
        .await
        .is_ok_and(|r| r.status().is_success());
    let sample_oid = *sample_order_id.lock().await;
    let support_ok = if let (Some(cust), Some(oid)) = (sample_customer, sample_oid) {
        client
            .post(format!("{base_url}/api/support/ask"))
            .bearer_auth(&cust.token)
            .json(&json!({ "order_id": oid, "question": "Where is my order?" }))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
    } else {
        false
    };

    for h in rider_handles {
        let _ = h.await;
    }

    let latencies = stats.dispatch_latencies_ms.lock().await;
    let p50 = percentile_ms(&latencies, 50);
    let p95 = percentile_ms(&latencies, 95);
    let placed = stats.orders_placed.load(Ordering::Relaxed);
    let ready = stats.orders_ready.load(Ordering::Relaxed);
    let accepted = stats.offers_accepted.load(Ordering::Relaxed);
    let dropped = stats.offers_dropped.load(Ordering::Relaxed);
    let delivered = stats.orders_delivered.load(Ordering::Relaxed);
    let sse = stats.sse_events_received.load(Ordering::Relaxed);
    let failures = stats.failures.load(Ordering::Relaxed);

    tracing::info!(
        placed,
        ready,
        accepted,
        dropped,
        delivered,
        sse_events = sse,
        surge_ok,
        support_ok,
        failures,
        p50_dispatch_ms = p50,
        p95_dispatch_ms = p95,
        "simulation complete"
    );

    if failures > 0 && delivered == 0 {
        return Err("simulation failed: zero orders delivered".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_handles_empty_single_and_sorted_samples() {
        assert_eq!(percentile_ms(&[], 50), 0);
        assert_eq!(percentile_ms(&[42], 95), 42);
        let data = [500, 100, 300, 200, 400];
        assert_eq!(percentile_ms(&data, 50), 300);
        assert_eq!(percentile_ms(&data, 95), 400);
    }
}
