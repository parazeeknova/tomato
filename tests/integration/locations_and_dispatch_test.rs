use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum_test::TestServer;
use futures::StreamExt;
use futures::future::join_all;
use serde_json::{Value, json};
use tomato::dispatch::{dispatch_order, sweep_expired_offers};
use tomato::locations::{RIDERS_GEO_KEY, RIDERS_HEARTBEAT_KEY, now_epoch_ms, sweep_offline_riders};
use tomato::payments::compute_hmac_hex;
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

async fn seed_actors(
    server: &TestServer,
    customers: usize,
    restaurants: usize,
    riders: usize,
    capacity: i32,
) -> Value {
    let resp = server
        .post("/api/eval/actors")
        .json(&json!({
            "customers": customers,
            "restaurants": restaurants,
            "riders": riders,
            "near": { "lat": 12.9716, "lng": 77.5946 },
            "rider_capacity": capacity
        }))
        .await;
    resp.assert_status(StatusCode::OK);
    resp.json()
}

async fn create_ready_order(
    server: &TestServer,
    secret: &str,
    cust_tok: &str,
    rest_id: &str,
    rest_tok: &str,
    dropoff: Value,
) -> Uuid {
    let idem = format!("p3-{}", Uuid::new_v4());
    let created: Value = server
        .post("/api/orders")
        .add_header(AUTHORIZATION, auth_hdr(cust_tok))
        .add_header(IDEM_KEY, HeaderValue::from_str(&idem).expect("idem"))
        .json(&json!({
            "restaurant_id": rest_id,
            "items": [{ "name": "Masala Dosa", "price": 10.0, "qty": 1 }],
            "dropoff": dropoff
        }))
        .await
        .json();
    let order_id = created["id"].as_str().expect("order id").to_owned();

    let wh_body = serde_json::to_vec(&json!({
        "id": format!("evt_{}", Uuid::new_v4()),
        "type": "payment.succeeded",
        "data": { "order_id": order_id, "amount": 10.0 }
    }))
    .expect("json");
    server
        .post("/api/payments/webhook")
        .add_header(X_SIG, sign_body(secret, &wh_body))
        .bytes(wh_body.into())
        .await
        .assert_status(StatusCode::OK);

    server
        .post(&format!("/api/orders/{order_id}/status"))
        .add_header(AUTHORIZATION, auth_hdr(rest_tok))
        .json(&json!({ "status": "READY" }))
        .await
        .assert_status(StatusCode::OK);

    Uuid::parse_str(&order_id).expect("uuid")
}

#[tokio::test]
async fn test_dispatch_double_assignment_race() {
    let ctx = TestContext::start().await;
    let server = Arc::new(TestServer::new(ctx.router()));
    let actors = seed_actors(&server, 1, 1, 1, 2).await;

    let cust_tok = actors["customers"][0]["token"].as_str().expect("cust");
    let rest_id = actors["restaurants"][0]["id"].as_str().expect("rest");
    let rest_tok = actors["restaurants"][0]["token"]
        .as_str()
        .expect("rest tok");
    let rider_id = actors["riders"][0]["id"].as_str().expect("rider id");
    let rider_tok = actors["riders"][0]["token"].as_str().expect("rider tok");

    let order_id = create_ready_order(
        &server,
        &ctx.config.payment_webhook_secret,
        cust_tok,
        rest_id,
        rest_tok,
        json!({ "lat": 12.980, "lng": 77.600 }),
    )
    .await;

    let offer_id = dispatch_order(&ctx.db, &ctx.redis, 30_000, 60_000, order_id)
        .await
        .expect("dispatch")
        .expect("offer created");

    let list_resp = server
        .get(&format!("/api/riders/{rider_id}/offers"))
        .add_header(AUTHORIZATION, auth_hdr(rider_tok))
        .await;
    list_resp.assert_status(StatusCode::OK);
    let offers_body: Value = list_resp.json();
    assert_eq!(offers_body["offers"].as_array().expect("offers").len(), 1);
    assert_eq!(offers_body["offers"][0]["offer_id"], offer_id.to_string());
    assert_eq!(offers_body["offers"][0]["order_id"], order_id.to_string());

    // 20 concurrent accepts on the exact same offer -> exactly 1 x 200, 19 x 409.
    let tasks = (0..20).map(|_| {
        let srv = Arc::clone(&server);
        let r_id = rider_id.to_owned();
        let tok = rider_tok.to_owned();
        async move {
            srv.post(&format!("/api/riders/{r_id}/offers/{offer_id}/accept"))
                .add_header(AUTHORIZATION, auth_hdr(&tok))
                .await
                .status_code()
        }
    });
    let statuses = join_all(tasks).await;
    let ok_count = statuses.iter().filter(|s| **s == StatusCode::OK).count();
    let conflict_count = statuses
        .iter()
        .filter(|s| **s == StatusCode::CONFLICT)
        .count();
    assert_eq!(ok_count, 1, "statuses: {statuses:?}");
    assert_eq!(conflict_count, 19, "statuses: {statuses:?}");

    let assigned_rider: Option<Uuid> =
        sqlx::query_scalar("SELECT rider_id FROM orders WHERE id = $1")
            .bind(order_id)
            .fetch_one(&ctx.db)
            .await
            .expect("order rider");
    assert_eq!(assigned_rider, Some(Uuid::parse_str(rider_id).expect("id")));
}

#[tokio::test]
async fn test_dispatch_capacity_overflow_race() {
    let ctx = TestContext::start().await;
    let server = Arc::new(TestServer::new(ctx.router()));
    let actors = seed_actors(&server, 1, 1, 1, 2).await;

    let cust_tok = actors["customers"][0]["token"].as_str().expect("cust");
    let rest_id = actors["restaurants"][0]["id"].as_str().expect("rest");
    let rest_tok = actors["restaurants"][0]["token"]
        .as_str()
        .expect("rest tok");
    let rider_id = Uuid::parse_str(actors["riders"][0]["id"].as_str().expect("rider")).expect("id");
    let rider_tok = actors["riders"][0]["token"].as_str().expect("rider tok");

    let mut offer_ids = Vec::with_capacity(5);
    for idx in 0..5 {
        let order_id = create_ready_order(
            &server,
            &ctx.config.payment_webhook_secret,
            cust_tok,
            rest_id,
            rest_tok,
            json!({ "lat": f64::from(idx).mul_add(0.001, 12.975), "lng": 77.598 }),
        )
        .await;
        let offer_id: Uuid = sqlx::query_scalar(
            "INSERT INTO dispatch_offers (order_id, rider_id, status, expires_at) \
             VALUES ($1, $2, 'PENDING', NOW() + interval '30 seconds') \
             RETURNING id",
        )
        .bind(order_id)
        .bind(rider_id)
        .fetch_one(&ctx.db)
        .await
        .expect("insert offer");
        offer_ids.push(offer_id);
    }

    // Rider with capacity=2 concurrently accepts 5 offers -> exactly 2 x 200, 3 x 409.
    let tasks = offer_ids.into_iter().map(|offer_id| {
        let srv = Arc::clone(&server);
        let tok = rider_tok.to_owned();
        async move {
            srv.post(&format!("/api/riders/{rider_id}/offers/{offer_id}/accept"))
                .add_header(AUTHORIZATION, auth_hdr(&tok))
                .await
                .status_code()
        }
    });
    let statuses = join_all(tasks).await;
    assert_eq!(
        statuses.iter().filter(|s| **s == StatusCode::OK).count(),
        2,
        "statuses: {statuses:?}"
    );
    assert_eq!(
        statuses
            .iter()
            .filter(|s| **s == StatusCode::CONFLICT)
            .count(),
        3,
        "statuses: {statuses:?}"
    );

    let active_count: i32 =
        sqlx::query_scalar("SELECT active_order_count FROM riders WHERE id = $1")
            .bind(rider_id)
            .fetch_one(&ctx.db)
            .await
            .expect("active_order_count");
    assert_eq!(active_count, 2);
}

#[tokio::test]
async fn test_offer_timeout_and_late_accept() {
    let ctx = TestContext::start().await;
    let server = TestServer::new(ctx.router());
    let actors = seed_actors(&server, 1, 1, 2, 2).await;

    let cust_tok = actors["customers"][0]["token"].as_str().expect("cust");
    let rest_id = actors["restaurants"][0]["id"].as_str().expect("rest");
    let rest_tok = actors["restaurants"][0]["token"]
        .as_str()
        .expect("rest tok");
    let rider1_id = Uuid::parse_str(actors["riders"][0]["id"].as_str().expect("r1")).expect("id");
    let rider1_tok = actors["riders"][0]["token"].as_str().expect("r1 tok");
    let rider2_id = Uuid::parse_str(actors["riders"][1]["id"].as_str().expect("r2")).expect("id");
    let rider2_tok = actors["riders"][1]["token"].as_str().expect("r2 tok");

    let order_id = create_ready_order(
        &server,
        &ctx.config.payment_webhook_secret,
        cust_tok,
        rest_id,
        rest_tok,
        json!({ "lat": 12.980, "lng": 77.600 }),
    )
    .await;

    // Place rider1 right at the restaurant, rider2 slightly farther.
    server
        .post(&format!("/api/riders/{rider1_id}/location"))
        .add_header(AUTHORIZATION, auth_hdr(rider1_tok))
        .json(&json!({ "lat": 12.9716, "lng": 77.5946 }))
        .await
        .assert_status(StatusCode::OK);
    server
        .post(&format!("/api/riders/{rider2_id}/location"))
        .add_header(AUTHORIZATION, auth_hdr(rider2_tok))
        .json(&json!({ "lat": 12.9750, "lng": 77.5980 }))
        .await
        .assert_status(StatusCode::OK);

    // OFFER_TIMEOUT_MS = 1000ms.
    let offer1 = dispatch_order(&ctx.db, &ctx.redis, 1_000, 60_000, order_id)
        .await
        .expect("dispatch 1")
        .expect("offer 1");

    tokio::time::sleep(Duration::from_millis(1_200)).await;

    // Late accept returns 409 OFFER_EXPIRED.
    let late = server
        .post(&format!("/api/riders/{rider1_id}/offers/{offer1}/accept"))
        .add_header(AUTHORIZATION, auth_hdr(rider1_tok))
        .await;
    // Note: rider1 might not be the exact closest if restaurant was jittered, so verify against
    // the actual offered rider below if needed; check DB directly.
    let offered_rider1: Uuid =
        sqlx::query_scalar("SELECT rider_id FROM dispatch_offers WHERE id = $1")
            .bind(offer1)
            .fetch_one(&ctx.db)
            .await
            .expect("offered rider");
    if offered_rider1 == rider1_id {
        late.assert_status(StatusCode::CONFLICT);
        assert_eq!(late.json::<Value>()["error"]["code"], "OFFER_EXPIRED");
    } else {
        let late_actual = server
            .post(&format!(
                "/api/riders/{offered_rider1}/offers/{offer1}/accept"
            ))
            .add_header(AUTHORIZATION, auth_hdr(rider2_tok))
            .await;
        late_actual.assert_status(StatusCode::CONFLICT);
        assert_eq!(
            late_actual.json::<Value>()["error"]["code"],
            "OFFER_EXPIRED"
        );
    }

    // Timeout sweeper + re-dispatch sends a fresh offer to the other rider.
    let _ = sweep_expired_offers(&ctx.db, &ctx.redis)
        .await
        .expect("sweep");
    let offer2 = dispatch_order(&ctx.db, &ctx.redis, 30_000, 60_000, order_id)
        .await
        .expect("dispatch 2")
        .expect("offer 2");
    assert_ne!(offer1, offer2);
    let offered_rider2: Uuid =
        sqlx::query_scalar("SELECT rider_id FROM dispatch_offers WHERE id = $1")
            .bind(offer2)
            .fetch_one(&ctx.db)
            .await
            .expect("offered rider 2");
    assert_ne!(offered_rider1, offered_rider2);
}

#[tokio::test]
async fn test_offline_rider_excluded() {
    let ctx = TestContext::start().await;
    let server = TestServer::new(ctx.router());
    let actors = seed_actors(&server, 1, 1, 2, 2).await;

    let cust_tok = actors["customers"][0]["token"].as_str().expect("cust");
    let rest_id = actors["restaurants"][0]["id"].as_str().expect("rest");
    let rest_tok = actors["restaurants"][0]["token"]
        .as_str()
        .expect("rest tok");
    let r1 = Uuid::parse_str(actors["riders"][0]["id"].as_str().expect("r1")).expect("id");
    let r2 = Uuid::parse_str(actors["riders"][1]["id"].as_str().expect("r2")).expect("id");

    // Make r1 stale (> RIDER_OFFLINE_MS = 2000ms) right on top of the restaurant.
    let mut conn = ctx.redis.clone();
    let stale_ms = now_epoch_ms() - 60_000;
    redis::cmd("GEOADD")
        .arg(RIDERS_GEO_KEY)
        .arg(77.5946_f64)
        .arg(12.9716_f64)
        .arg(r1.to_string())
        .query_async::<i64>(&mut conn)
        .await
        .expect("GEOADD");
    redis::cmd("ZADD")
        .arg(RIDERS_HEARTBEAT_KEY)
        .arg(stale_ms)
        .arg(r1.to_string())
        .query_async::<i64>(&mut conn)
        .await
        .expect("ZADD");

    let order_id = create_ready_order(
        &server,
        &ctx.config.payment_webhook_secret,
        cust_tok,
        rest_id,
        rest_tok,
        json!({ "lat": 12.980, "lng": 77.600 }),
    )
    .await;

    // Read-time heartbeat filter skips stale r1 and selects online r2.
    let offer = dispatch_order(&ctx.db, &ctx.redis, 30_000, 2_000, order_id)
        .await
        .expect("dispatch")
        .expect("offer");
    let chosen: Uuid = sqlx::query_scalar("SELECT rider_id FROM dispatch_offers WHERE id = $1")
        .bind(offer)
        .fetch_one(&ctx.db)
        .await
        .expect("chosen");
    assert_eq!(chosen, r2);

    // Offline sweeper purges stale r1 from both riders:geo and riders:heartbeat.
    let swept = sweep_offline_riders(&ctx.redis, 2_000)
        .await
        .expect("sweep offline");
    assert_eq!(swept, 1);
    let score: Option<f64> = redis::cmd("ZSCORE")
        .arg(RIDERS_HEARTBEAT_KEY)
        .arg(r1.to_string())
        .query_async(&mut conn)
        .await
        .expect("ZSCORE");
    assert!(score.is_none());
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn test_batching_surge_and_location_pubsub() {
    let ctx = TestContext::start().await;
    let server = TestServer::new(ctx.router());
    let actors = seed_actors(&server, 1, 1, 1, 2).await;

    let cust_tok = actors["customers"][0]["token"].as_str().expect("cust");
    let rest_id = actors["restaurants"][0]["id"].as_str().expect("rest");
    let rest_tok = actors["restaurants"][0]["token"]
        .as_str()
        .expect("rest tok");
    let rider_id = Uuid::parse_str(actors["riders"][0]["id"].as_str().expect("rider")).expect("id");
    let rider_tok = actors["riders"][0]["token"].as_str().expect("rider tok");

    // 1st order accepted by rider (active_order_count = 1).
    let o1 = create_ready_order(
        &server,
        &ctx.config.payment_webhook_secret,
        cust_tok,
        rest_id,
        rest_tok,
        json!({ "lat": 12.985, "lng": 77.605 }),
    )
    .await;
    let offer1 = dispatch_order(&ctx.db, &ctx.redis, 30_000, 60_000, o1)
        .await
        .expect("d1")
        .expect("o1");
    server
        .post(&format!("/api/riders/{rider_id}/offers/{offer1}/accept"))
        .add_header(AUTHORIZATION, auth_hdr(rider_tok))
        .await
        .assert_status(StatusCode::OK);

    // 2nd nearby order batches onto the same rider (batched = true, active_order_count = 2).
    let o2 = create_ready_order(
        &server,
        &ctx.config.payment_webhook_secret,
        cust_tok,
        rest_id,
        rest_tok,
        json!({ "lat": 12.986, "lng": 77.606 }),
    )
    .await;
    let offer2 = dispatch_order(&ctx.db, &ctx.redis, 30_000, 60_000, o2)
        .await
        .expect("d2")
        .expect("o2");
    let accept2 = server
        .post(&format!("/api/riders/{rider_id}/offers/{offer2}/accept"))
        .add_header(AUTHORIZATION, auth_hdr(rider_tok))
        .await;
    accept2.assert_status(StatusCode::OK);
    let body2: Value = accept2.json();
    assert_eq!(body2["batched"], true);
    assert_eq!(body2["active_order_count"], 2);

    // 3rd unassigned READY order with 0 free slots activates surge (ratio = 1.0? wait: add 2
    // more!).
    let _o3 = create_ready_order(
        &server,
        &ctx.config.payment_webhook_secret,
        cust_tok,
        rest_id,
        rest_tok,
        json!({ "lat": 12.990, "lng": 77.610 }),
    )
    .await;
    let _o4 = create_ready_order(
        &server,
        &ctx.config.payment_webhook_secret,
        cust_tok,
        rest_id,
        rest_tok,
        json!({ "lat": 12.991, "lng": 77.611 }),
    )
    .await;
    let surge: Value = server.get("/api/dispatch/surge").await.json();
    assert_eq!(surge["active"], true);
    assert_eq!(surge["initial_radius_km"], 5.0);

    // Location update publishes live ETA over Redis Pub/Sub for active order o1.
    let client = redis::Client::open(ctx.redis_url.as_str()).expect("client");
    let mut pubsub = client.get_async_pubsub().await.expect("pubsub");
    pubsub
        .subscribe(format!("order:track:{o1}"))
        .await
        .expect("sub");

    let ping = server
        .post(&format!("/api/riders/{rider_id}/location"))
        .add_header(AUTHORIZATION, auth_hdr(rider_tok))
        .json(&json!({ "lat": 12.974, "lng": 77.596, "speed_kmh": 25.0, "heading": 45.0 }))
        .await;
    ping.assert_status(StatusCode::OK);
    assert!(
        ping.json::<Value>()["active_orders_notified"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );

    let msg = tokio::time::timeout(Duration::from_secs(3), pubsub.on_message().next())
        .await
        .expect("timeout")
        .expect("msg");
    let payload: Value =
        serde_json::from_str(&msg.get_payload::<String>().expect("str")).expect("json");
    assert_eq!(payload["event_type"], "LOCATION_UPDATE");
    assert!(payload["eta_seconds"].as_i64().is_some());

    // Another actor cannot spoof this rider's location (403 Forbidden).
    let spoof = server
        .post(&format!("/api/riders/{rider_id}/location"))
        .add_header(AUTHORIZATION, auth_hdr(cust_tok))
        .json(&json!({ "lat": 12.974, "lng": 77.596 }))
        .await;
    spoof.assert_status(StatusCode::FORBIDDEN);
}
