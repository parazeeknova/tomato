use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::TestServer;
use futures::StreamExt;
use futures::future::join_all;
use serde_json::{Value, json};
use tomato::payments::compute_hmac_hex;
use uuid::Uuid;

use crate::test_helpers::TestContext;

const IDEM_KEY: HeaderName = HeaderName::from_static("idempotency-key");
const X_SIG: HeaderName = HeaderName::from_static("x-signature");

fn auth_hdr(token: &str) -> HeaderValue {
    HeaderValue::from_str(&format!("Bearer {token}")).expect("auth header")
}

fn now_secs() -> i64 {
    let s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    i64::try_from(s).expect("i64")
}

fn sign_body(secret: &str, ts: i64, raw: &[u8]) -> HeaderValue {
    let sig = compute_hmac_hex(secret, ts, raw).expect("hmac");
    HeaderValue::from_str(&format!("t={ts},v1={sig}")).expect("sig header")
}

fn assert_error_envelope(body: &Value, expected_code: &str) {
    assert_eq!(body["error"]["code"], expected_code, "body: {body}");
    assert!(body["error"]["message"].is_string(), "body: {body}");
    assert!(body["error"]["details"].is_object(), "body: {body}");
}

async fn seed_basic_actors(
    server: &TestServer,
    customers: usize,
    restaurants: usize,
    riders: usize,
) -> Value {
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

async fn create_order(server: &TestServer, cust_tok: &str, rest_id: &str, idem_key: &str) -> Value {
    let resp = server
        .post("/api/orders")
        .add_header(AUTHORIZATION, auth_hdr(cust_tok))
        .add_header(IDEM_KEY, HeaderValue::from_str(idem_key).expect("key"))
        .json(&json!({
            "restaurant_id": rest_id,
            "items": [{ "name": "Dosa", "price": 12.50, "qty": 2 }],
            "dropoff": { "lat": 12.978, "lng": 77.602 }
        }))
        .await;
    resp.assert_status(StatusCode::CREATED);
    let body: Value = resp.json();
    assert_eq!(body["status"], "PLACED");
    assert_eq!(body["total"], 25.0);
    assert!(body["id"].is_string());
    body
}

#[tokio::test]
async fn test_idempotent_order_creation_race() {
    let ctx = TestContext::start().await;
    let server = Arc::new(TestServer::new(ctx.router()));
    let actors = seed_basic_actors(&server, 2, 1, 0).await;

    let cust1_tok = actors["customers"][0]["token"].as_str().expect("tok");
    let cust2_tok = actors["customers"][1]["token"].as_str().expect("tok");
    let rest_id = actors["restaurants"][0]["id"].as_str().expect("rest id");

    // Missing Idempotency-Key -> 400.
    let missing_resp = server
        .post("/api/orders")
        .add_header(AUTHORIZATION, auth_hdr(cust1_tok))
        .json(&json!({ "restaurant_id": rest_id, "items": [] }))
        .await;
    missing_resp.assert_status(StatusCode::BAD_REQUEST);
    assert_error_envelope(&missing_resp.json(), "MISSING_IDEMPOTENCY_KEY");

    // 12 concurrent identical requests -> 1 DB row & identical order ID.
    let payload = json!({
        "restaurant_id": rest_id,
        "items": [{ "name": "Biryani", "price": 15.0, "qty": 2 }]
    });
    let tasks = (0..12).map(|_| {
        let srv = Arc::clone(&server);
        let tok = cust1_tok.to_owned();
        let body = payload.clone();
        async move {
            let resp = srv
                .post("/api/orders")
                .add_header(AUTHORIZATION, auth_hdr(&tok))
                .add_header(IDEM_KEY, HeaderValue::from_static("race-key-001"))
                .json(&body)
                .await;
            resp.assert_status(StatusCode::CREATED);
            resp.json::<Value>()
        }
    });

    let results = join_all(tasks).await;
    let first_id = results[0]["id"].as_str().expect("id").to_owned();
    for r in &results {
        assert_eq!(r["id"], first_id);
        assert_eq!(r["total"], 30.0);
        assert_eq!(r["status"], "PLACED");
    }

    let order_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM orders")
        .fetch_one(&ctx.db)
        .await
        .expect("count orders");
    assert_eq!(order_count, 1);

    // Mismatched body with same key -> 409 IDEMPOTENCY_CONFLICT.
    let conflict_resp = server
        .post("/api/orders")
        .add_header(AUTHORIZATION, auth_hdr(cust1_tok))
        .add_header(IDEM_KEY, HeaderValue::from_static("race-key-001"))
        .json(&json!({
            "restaurant_id": rest_id,
            "items": [{ "name": "Biryani", "price": 99.0, "qty": 1 }]
        }))
        .await;
    conflict_resp.assert_status(StatusCode::CONFLICT);
    assert_error_envelope(&conflict_resp.json(), "IDEMPOTENCY_CONFLICT");

    // Different actor reusing same Idempotency-Key gets an independent order.
    let other_order = create_order(&server, cust2_tok, rest_id, "race-key-001").await;
    assert_ne!(other_order["id"], first_id);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn test_order_state_machine_and_cancellation_releases_capacity() {
    let ctx = TestContext::start().await;
    let server = TestServer::new(ctx.router());
    let actors = seed_basic_actors(&server, 2, 1, 1).await;

    let cust_tok = actors["customers"][0]["token"].as_str().expect("cust");
    let stranger_tok = actors["customers"][1]["token"].as_str().expect("stranger");
    let rest_id = actors["restaurants"][0]["id"].as_str().expect("rest id");
    let rest_tok = actors["restaurants"][0]["token"]
        .as_str()
        .expect("rest tok");
    let rider_id = Uuid::parse_str(actors["riders"][0]["id"].as_str().expect("rider")).expect("id");

    let order = create_order(&server, cust_tok, rest_id, "cancel-flow-1").await;
    let order_id = order["id"].as_str().expect("order id");
    let order_uuid = Uuid::parse_str(order_id).expect("uuid");

    // Unpaid PLACED -> ACCEPTED rejected with 409 PAYMENT_REQUIRED.
    let unpaid = server
        .post(&format!("/api/orders/{order_id}/status"))
        .add_header(AUTHORIZATION, auth_hdr(rest_tok))
        .json(&json!({ "status": "ACCEPTED" }))
        .await;
    unpaid.assert_status(StatusCode::CONFLICT);
    assert_error_envelope(&unpaid.json(), "PAYMENT_REQUIRED");

    // Stranger rejected with 403 on GET /api/orders/{id}.
    let denied = server
        .get(&format!("/api/orders/{order_id}"))
        .add_header(AUTHORIZATION, auth_hdr(stranger_tok))
        .await;
    denied.assert_status(StatusCode::FORBIDDEN);
    assert_error_envelope(&denied.json(), "FORBIDDEN");

    // Payment webhook moves PLACED -> ACCEPTED and marks PAID.
    let wh_body = serde_json::to_vec(&json!({
        "id": "evt_cancel_flow_1",
        "type": "payment.succeeded",
        "data": { "order_id": order_id, "amount": 25.0 }
    }))
    .expect("json");
    let ts = now_secs();
    let wh_resp = server
        .post("/api/payments/webhook")
        .add_header(
            X_SIG,
            sign_body(&ctx.config.payment_webhook_secret, ts, &wh_body),
        )
        .bytes(wh_body.into())
        .await;
    wh_resp.assert_status(StatusCode::OK);

    // Idempotent ACCEPTED replay succeeds.
    let replay = server
        .post(&format!("/api/orders/{order_id}/status"))
        .add_header(AUTHORIZATION, auth_hdr(rest_tok))
        .json(&json!({ "status": "ACCEPTED" }))
        .await;
    replay.assert_status(StatusCode::OK);

    // ACCEPTED -> READY enqueues onto Redis dispatch:stream.
    let ready = server
        .post(&format!("/api/orders/{order_id}/status"))
        .add_header(AUTHORIZATION, auth_hdr(rest_tok))
        .json(&json!({ "status": "READY" }))
        .await;
    ready.assert_status(StatusCode::OK);
    assert_eq!(ready.json::<Value>()["status"], "READY");

    let mut conn = ctx.redis.clone();
    let stream_len: i64 = redis::cmd("XLEN")
        .arg("dispatch:stream")
        .query_async(&mut conn)
        .await
        .expect("XLEN");
    assert_eq!(stream_len, 1);

    // Simulate assigned rider + active Redis set + pending offer to test READY -> CANCELLED
    // cleanup.
    sqlx::query("UPDATE orders SET rider_id = $2, assigned_at = NOW() WHERE id = $1")
        .bind(order_uuid)
        .bind(rider_id)
        .execute(&ctx.db)
        .await
        .expect("assign rider");
    sqlx::query("UPDATE riders SET active_order_count = 1 WHERE id = $1")
        .bind(rider_id)
        .execute(&ctx.db)
        .await
        .expect("inc rider");
    sqlx::query(
        "INSERT INTO dispatch_offers (order_id, rider_id, status, expires_at) \
         VALUES ($1, $2, 'PENDING', NOW() + interval '30 seconds')",
    )
    .bind(order_uuid)
    .bind(rider_id)
    .execute(&ctx.db)
    .await
    .expect("insert offer");
    redis::cmd("SADD")
        .arg(format!("rider:active_orders:{rider_id}"))
        .arg(order_id)
        .query_async::<i64>(&mut conn)
        .await
        .expect("SADD");

    // Cancel releases rider capacity, cancels pending offer, and removes Redis active set entry.
    let cancel = server
        .post(&format!("/api/orders/{order_id}/status"))
        .add_header(AUTHORIZATION, auth_hdr(cust_tok))
        .json(&json!({ "status": "CANCELLED" }))
        .await;
    cancel.assert_status(StatusCode::OK);
    assert_eq!(cancel.json::<Value>()["status"], "CANCELLED");

    let active_count: i32 =
        sqlx::query_scalar("SELECT active_order_count FROM riders WHERE id = $1")
            .bind(rider_id)
            .fetch_one(&ctx.db)
            .await
            .expect("active_order_count");
    assert_eq!(active_count, 0);

    let offer_status: String =
        sqlx::query_scalar("SELECT status FROM dispatch_offers WHERE order_id = $1")
            .bind(order_uuid)
            .fetch_one(&ctx.db)
            .await
            .expect("offer status");
    assert_eq!(offer_status, "CANCELLED");

    let in_active_set: i64 = redis::cmd("SISMEMBER")
        .arg(format!("rider:active_orders:{rider_id}"))
        .arg(order_id)
        .query_async(&mut conn)
        .await
        .expect("SISMEMBER");
    assert_eq!(in_active_set, 0);

    // Terminal state rejects subsequent transitions.
    let post_cancel = server
        .post(&format!("/api/orders/{order_id}/status"))
        .add_header(AUTHORIZATION, auth_hdr(rest_tok))
        .json(&json!({ "status": "READY" }))
        .await;
    post_cancel.assert_status(StatusCode::CONFLICT);
    assert_error_envelope(&post_cancel.json(), "INVALID_STATE_TRANSITION");
}

#[tokio::test]
async fn test_order_full_delivery_lifecycle() {
    let ctx = TestContext::start().await;
    let server = TestServer::new(ctx.router());
    let actors = seed_basic_actors(&server, 1, 1, 1).await;

    let cust_tok = actors["customers"][0]["token"].as_str().expect("cust");
    let rest_id = actors["restaurants"][0]["id"].as_str().expect("rest id");
    let rest_tok = actors["restaurants"][0]["token"]
        .as_str()
        .expect("rest tok");
    let rider_id = Uuid::parse_str(actors["riders"][0]["id"].as_str().expect("rider")).expect("id");
    let rider_tok = actors["riders"][0]["token"].as_str().expect("rider tok");

    let order = create_order(&server, cust_tok, rest_id, "deliver-flow-1").await;
    let order_id = order["id"].as_str().expect("order id");
    let order_uuid = Uuid::parse_str(order_id).expect("uuid");

    let wh_body = serde_json::to_vec(&json!({
        "id": "evt_deliver_1",
        "type": "payment.succeeded",
        "data": { "order_id": order_id, "amount": 25.0 }
    }))
    .expect("json");
    server
        .post("/api/payments/webhook")
        .add_header(
            X_SIG,
            sign_body(&ctx.config.payment_webhook_secret, now_secs(), &wh_body),
        )
        .bytes(wh_body.into())
        .await
        .assert_status(StatusCode::OK);

    server
        .post(&format!("/api/orders/{order_id}/status"))
        .add_header(AUTHORIZATION, auth_hdr(rest_tok))
        .json(&json!({ "status": "READY" }))
        .await
        .assert_status(StatusCode::OK);

    sqlx::query("UPDATE orders SET rider_id = $2, assigned_at = NOW() WHERE id = $1")
        .bind(order_uuid)
        .bind(rider_id)
        .execute(&ctx.db)
        .await
        .expect("assign");
    sqlx::query("UPDATE riders SET active_order_count = 1 WHERE id = $1")
        .bind(rider_id)
        .execute(&ctx.db)
        .await
        .expect("inc");

    let pickup = server
        .post(&format!("/api/orders/{order_id}/status"))
        .add_header(AUTHORIZATION, auth_hdr(rider_tok))
        .json(&json!({ "status": "PICKED_UP" }))
        .await;
    pickup.assert_status(StatusCode::OK);
    assert_eq!(pickup.json::<Value>()["status"], "PICKED_UP");

    let delivered = server
        .post(&format!("/api/orders/{order_id}/status"))
        .add_header(AUTHORIZATION, auth_hdr(rider_tok))
        .json(&json!({ "status": "DELIVERED" }))
        .await;
    delivered.assert_status(StatusCode::OK);
    assert_eq!(delivered.json::<Value>()["status"], "DELIVERED");

    let active_count: i32 =
        sqlx::query_scalar("SELECT active_order_count FROM riders WHERE id = $1")
            .bind(rider_id)
            .fetch_one(&ctx.db)
            .await
            .expect("active");
    assert_eq!(active_count, 0);

    // Terminal DELIVERED rejects CANCELLED.
    let bad = server
        .post(&format!("/api/orders/{order_id}/status"))
        .add_header(AUTHORIZATION, auth_hdr(cust_tok))
        .json(&json!({ "status": "CANCELLED" }))
        .await;
    bad.assert_status(StatusCode::CONFLICT);
    assert_error_envelope(&bad.json(), "INVALID_STATE_TRANSITION");
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn test_payment_webhook_security_and_concurrent_replay() {
    let ctx = TestContext::start().await;
    let server = Arc::new(TestServer::new(ctx.router()));
    let actors = seed_basic_actors(&server, 1, 1, 0).await;

    let cust_tok = actors["customers"][0]["token"].as_str().expect("cust");
    let rest_id = actors["restaurants"][0]["id"].as_str().expect("rest id");
    let order = create_order(&server, cust_tok, rest_id, "wh-sec-1").await;
    let order_id = order["id"].as_str().expect("order id");
    let order_uuid = Uuid::parse_str(order_id).expect("uuid");
    let secret = ctx.config.payment_webhook_secret.as_str();

    let raw_body = serde_json::to_vec(&json!({
        "id": "evt_sec_1",
        "type": "payment.succeeded",
        "data": { "order_id": order_id, "amount": 25.0 }
    }))
    .expect("json");
    let ts = now_secs();

    // Missing signature -> 401.
    let resp = server
        .post("/api/payments/webhook")
        .bytes(raw_body.clone().into())
        .await;
    resp.assert_status(StatusCode::UNAUTHORIZED);
    assert_error_envelope(&resp.json(), "INVALID_SIGNATURE");

    // Tampered body (single trailing space) -> 401.
    let mut tampered = raw_body.clone();
    tampered.push(b' ');
    let resp = server
        .post("/api/payments/webhook")
        .add_header(X_SIG, sign_body(secret, ts, &raw_body))
        .bytes(tampered.into())
        .await;
    resp.assert_status(StatusCode::UNAUTHORIZED);

    // Wrong secret & expired/future timestamps -> 401.
    for bad_sig in [
        sign_body("wrong_secret", ts, &raw_body),
        sign_body(secret, ts - 301, &raw_body),
        sign_body(secret, ts + 301, &raw_body),
    ] {
        let resp = server
            .post("/api/payments/webhook")
            .add_header(X_SIG, bad_sig)
            .bytes(raw_body.clone().into())
            .await;
        resp.assert_status(StatusCode::UNAUTHORIZED);
    }

    // Valid signature with invalid JSON -> 400.
    let bad_json = b"{not-json";
    let resp = server
        .post("/api/payments/webhook")
        .add_header(X_SIG, sign_body(secret, ts, bad_json))
        .bytes(bad_json.to_vec().into())
        .await;
    resp.assert_status(StatusCode::BAD_REQUEST);
    assert_error_envelope(&resp.json(), "INVALID_PAYLOAD");

    // Subscribe to Redis tracking Pub/Sub before delivering webhook.
    let client = redis::Client::open(ctx.redis_url.as_str()).expect("redis client");
    let mut pubsub = client.get_async_pubsub().await.expect("pubsub");
    pubsub
        .subscribe(format!("order:track:{order_id}"))
        .await
        .expect("subscribe");

    // 10 concurrent identical deliveries -> ALL 200 OK, exactly 1 processed and 9 duplicate.
    let sig = sign_body(secret, ts, &raw_body);
    let tasks = (0..10).map(|_| {
        let srv = Arc::clone(&server);
        let hdr = sig.clone();
        let body = raw_body.clone();
        async move {
            let resp = srv
                .post("/api/payments/webhook")
                .add_header(X_SIG, hdr)
                .bytes(body.into())
                .await;
            resp.assert_status(StatusCode::OK);
            resp.json::<Value>()
        }
    });

    let results = join_all(tasks).await;
    let processed_count = results
        .iter()
        .filter(|r| r["status"] == "processed")
        .count();
    let duplicate_count = results
        .iter()
        .filter(|r| r["status"] == "duplicate")
        .count();
    assert_eq!(processed_count, 1);
    assert_eq!(duplicate_count, 9);

    let accepted_events: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM order_events WHERE order_id = $1 AND to_status = 'ACCEPTED'",
    )
    .bind(order_uuid)
    .fetch_one(&ctx.db)
    .await
    .expect("count events");
    assert_eq!(accepted_events, 1);

    let msg = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        pubsub.on_message().next(),
    )
    .await
    .expect("pubsub timeout")
    .expect("pubsub message");
    let payload: String = msg.get_payload().expect("payload");
    let evt: Value = serde_json::from_str(&payload).expect("json");
    assert_eq!(evt["status"], "ACCEPTED");
    assert_eq!(evt["payment_status"], "PAID");
}
