use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::TestServer;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tomato::dispatch::dispatch_order;
use tomato::middleware::check_sliding_window;
use tomato::payments::compute_hmac_hex;
use tomato::tracking::spawn_pubsub_multiplexer;
use uuid::Uuid;

use crate::test_helpers::TestContext;

const IDEM_KEY: HeaderName = HeaderName::from_static("idempotency-key");
const X_SIG: HeaderName = HeaderName::from_static("x-signature");

fn auth_hdr(token: &str) -> HeaderValue {
    HeaderValue::from_str(&format!("Bearer {token}")).expect("auth header")
}

fn sign_body(secret: &str, raw: &[u8]) -> HeaderValue {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    let ts = i64::try_from(secs).expect("i64");
    let sig = compute_hmac_hex(secret, ts, raw).expect("hmac");
    HeaderValue::from_str(&format!("t={ts},v1={sig}")).expect("sig header")
}

async fn seed(server: &TestServer, customers: usize, restaurants: usize, riders: usize) -> Value {
    let resp = server
        .post("/api/eval/actors")
        .json(&json!({
            "customers": customers,
            "restaurants": restaurants,
            "riders": riders,
            "near": { "lat": 12.9716, "lng": 77.5946 },
            "rider_capacity": 2
        }))
        .await;
    resp.assert_status(StatusCode::OK);
    resp.json()
}

async fn place_order(server: &TestServer, cust_tok: &str, rest_id: &str) -> Uuid {
    let idem = format!("p4-{}", Uuid::new_v4());
    let body: Value = server
        .post("/api/orders")
        .add_header(AUTHORIZATION, auth_hdr(cust_tok))
        .add_header(IDEM_KEY, HeaderValue::from_str(&idem).expect("idem"))
        .json(&json!({
            "restaurant_id": rest_id,
            "items": [{ "name": "Paneer Roll", "price": 14.0, "qty": 1 }],
            "dropoff": { "lat": 13.005, "lng": 77.625 }
        }))
        .await
        .json();
    Uuid::parse_str(body["id"].as_str().expect("id")).expect("uuid")
}

async fn pay_and_ready(server: &TestServer, secret: &str, rest_tok: &str, order_id: Uuid) {
    let wh = serde_json::to_vec(&json!({
        "id": format!("evt_{}", Uuid::new_v4()),
        "type": "payment.succeeded",
        "data": { "order_id": order_id, "amount": 14.0 }
    }))
    .expect("json");
    server
        .post("/api/payments/webhook")
        .add_header(X_SIG, sign_body(secret, &wh))
        .bytes(wh.into())
        .await
        .assert_status(StatusCode::OK);
    server
        .post(&format!("/api/orders/{order_id}/status"))
        .add_header(AUTHORIZATION, auth_hdr(rest_tok))
        .json(&json!({ "status": "READY" }))
        .await
        .assert_status(StatusCode::OK);
}

#[tokio::test]
async fn test_sse_live_tracking_and_eta() {
    let ctx = TestContext::start().await;
    let state = ctx.state();
    let shutdown = CancellationToken::new();
    let mux = spawn_pubsub_multiplexer(
        ctx.redis_url.clone(),
        state.tracking_hub.clone(),
        shutdown.clone(),
    );

    let server = TestServer::new(tomato::build_router(state.clone()));
    let actors = seed(&server, 1, 1, 1).await;
    let cust_tok = actors["customers"][0]["token"].as_str().expect("cust");
    let rest_id = actors["restaurants"][0]["id"].as_str().expect("rest");
    let rest_tok = actors["restaurants"][0]["token"]
        .as_str()
        .expect("rest tok");
    let rider_id = Uuid::parse_str(actors["riders"][0]["id"].as_str().expect("rider")).expect("id");
    let rider_tok = actors["riders"][0]["token"].as_str().expect("rider tok");

    let order_id = place_order(&server, cust_tok, rest_id).await;
    pay_and_ready(
        &server,
        &ctx.config.payment_webhook_secret,
        rest_tok,
        order_id,
    )
    .await;
    let offer_id = dispatch_order(&ctx.db, &ctx.redis, 30_000, 60_000, order_id)
        .await
        .expect("dispatch")
        .expect("offer");
    server
        .post(&format!("/api/riders/{rider_id}/offers/{offer_id}/accept"))
        .add_header(AUTHORIZATION, auth_hdr(rider_tok))
        .await
        .assert_status(StatusCode::OK);
    server
        .post(&format!("/api/orders/{order_id}/status"))
        .add_header(AUTHORIZATION, auth_hdr(rider_tok))
        .json(&json!({ "status": "PICKED_UP" }))
        .await
        .assert_status(StatusCode::OK);

    // Subscribe to the shared TrackingHub before moving rider closer.
    let mut rx = state.tracking_hub.subscribe(order_id);
    // Allow PSUBSCRIBE task to finish connecting before publishing.
    tokio::time::sleep(Duration::from_millis(250)).await;

    // Move rider far -> near and assert live events arrive with decreasing ETA.
    server
        .post(&format!("/api/riders/{rider_id}/location"))
        .add_header(AUTHORIZATION, auth_hdr(rider_tok))
        .json(&json!({ "lat": 12.9716, "lng": 77.5946, "speed_kmh": 24.0 }))
        .await
        .assert_status(StatusCode::OK);
    let msg1: Value = serde_json::from_str(
        &tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("t1")
            .expect("rx1"),
    )
    .expect("json1");
    let eta1 = msg1["eta_seconds"].as_i64().expect("eta1");

    server
        .post(&format!("/api/riders/{rider_id}/location"))
        .add_header(AUTHORIZATION, auth_hdr(rider_tok))
        .json(&json!({ "lat": 12.999, "lng": 77.619, "speed_kmh": 24.0 }))
        .await
        .assert_status(StatusCode::OK);
    let msg2: Value = serde_json::from_str(
        &tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("t2")
            .expect("rx2"),
    )
    .expect("json2");
    let eta2 = msg2["eta_seconds"].as_i64().expect("eta2");
    assert!(eta1 > eta2, "expected ETA to decrease: {eta1} -> {eta2}");

    // Verify SSE headers and ?token= auth on GET /api/orders/{id}/track against a live socket.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let serve_router = tomato::build_router(state);
    let srv_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });

    let resp = reqwest::get(format!(
        "http://{addr}/api/orders/{order_id}/track?token={cust_tok}"
    ))
    .await
    .expect("sse req");
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        resp.headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("text/event-stream"))
    );
    assert_eq!(
        resp.headers()
            .get("x-accel-buffering")
            .and_then(|v| v.to_str().ok()),
        Some("no")
    );

    srv_handle.abort();
    shutdown.cancel();
    let _ = mux.await;
}

#[tokio::test]
async fn test_ai_support_grounded() {
    let ctx = TestContext::start().await;
    let server = TestServer::new(ctx.router());
    let actors = seed(&server, 1, 1, 0).await;
    let cust_tok = actors["customers"][0]["token"].as_str().expect("cust");
    let rest_id = actors["restaurants"][0]["id"].as_str().expect("rest");
    let rest_tok = actors["restaurants"][0]["token"]
        .as_str()
        .expect("rest tok");

    // 1. PAYMENT_PENDING order.
    let unpaid_id = place_order(&server, cust_tok, rest_id).await;
    let resp = server
        .post("/api/support/ask")
        .add_header(AUTHORIZATION, auth_hdr(cust_tok))
        .json(&json!({ "order_id": unpaid_id, "question": "Why is my order delayed?" }))
        .await;
    resp.assert_status(StatusCode::OK);
    let body: Value = resp.json();
    assert_eq!(body["order_status"], "PLACED");
    assert_eq!(body["delay_reason"], "PAYMENT_PENDING");
    assert!(
        body["answer"]
            .as_str()
            .is_some_and(|s| s.contains("payment"))
    );

    // 2. NO_RIDER_AVAILABLE order (READY with expired offer & no rider).
    let no_rider_id = place_order(&server, cust_tok, rest_id).await;
    pay_and_ready(
        &server,
        &ctx.config.payment_webhook_secret,
        rest_tok,
        no_rider_id,
    )
    .await;
    sqlx::query(
        "INSERT INTO dispatch_offers (order_id, rider_id, status, expires_at) \
         SELECT $1, id, 'EXPIRED', NOW() - interval '10 seconds' FROM riders LIMIT 1",
    )
    .bind(no_rider_id)
    .execute(&ctx.db)
    .await
    .ok();
    // Backdate ready_at so NO_RIDER_AVAILABLE triggers even with 0 riders seeded.
    sqlx::query("UPDATE orders SET ready_at = NOW() - interval '120 seconds' WHERE id = $1")
        .bind(no_rider_id)
        .execute(&ctx.db)
        .await
        .expect("backdate ready_at");

    let resp2 = server
        .post("/api/support/ask")
        .add_header(AUTHORIZATION, auth_hdr(cust_tok))
        .json(&json!({ "order_id": no_rider_id, "question": "Where is my rider?" }))
        .await;
    resp2.assert_status(StatusCode::OK);
    let body2: Value = resp2.json();
    assert_eq!(body2["order_status"], "READY");
    assert_eq!(body2["delay_reason"], "NO_RIDER_AVAILABLE");

    let persisted: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM support_classifications")
        .fetch_one(&ctx.db)
        .await
        .expect("count classifications");
    assert_eq!(persisted, 2);
}

#[tokio::test]
async fn test_rate_limit_headers_and_429() {
    let ctx = TestContext::start().await;
    let server = TestServer::new(ctx.router());
    let actors = seed(&server, 1, 0, 0).await;
    let cust_tok = actors["customers"][0]["token"].as_str().expect("cust");

    // General API request includes X-RateLimit-* headers.
    let resp = server
        .get("/api/auth/me")
        .add_header(AUTHORIZATION, auth_hdr(cust_tok))
        .await;
    resp.assert_status(StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("x-ratelimit-limit")
            .and_then(|v| v.to_str().ok()),
        Some("300")
    );
    assert!(resp.headers().get("x-ratelimit-remaining").is_some());

    // Exhaust Lua sliding window directly (fast & deterministic).
    for _ in 0..3 {
        let (allowed, ..) = check_sliding_window(&ctx.redis, "rl:test:unit", 3)
            .await
            .expect("rl");
        assert!(allowed);
    }
    let (allowed, remaining, retry_after) = check_sliding_window(&ctx.redis, "rl:test:unit", 3)
        .await
        .expect("rl");
    assert!(!allowed);
    assert_eq!(remaining, 0);
    assert!(retry_after >= 1);

    // Exhaust live actor bucket and confirm HTTP 429 RATE_LIMITED with Retry-After.
    let cust_id = actors["customers"][0]["id"].as_str().expect("id");
    let key = format!("rl:api:actor:{cust_id}");
    for _ in 0..305 {
        let (ok, ..) = check_sliding_window(&ctx.redis, &key, 300)
            .await
            .expect("fill");
        if !ok {
            break;
        }
    }
    let limited = server
        .get("/api/auth/me")
        .add_header(AUTHORIZATION, auth_hdr(cust_tok))
        .await;
    limited.assert_status(StatusCode::TOO_MANY_REQUESTS);
    assert!(limited.headers().get("retry-after").is_some());
    assert_eq!(
        limited
            .headers()
            .get("x-ratelimit-remaining")
            .and_then(|v| v.to_str().ok()),
        Some("0")
    );
    assert_eq!(limited.json::<Value>()["error"]["code"], "RATE_LIMITED");
}
