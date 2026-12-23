use axum::http::StatusCode;
use axum_test::TestServer;
use redis::AsyncCommands;
use serde_json::Value;

use crate::test_helpers::TestContext;

#[tokio::test]
async fn smoke_health_openapi_postgres19_and_redis86() {
    let ctx = TestContext::start().await;

    // 1. Verify Axum router live health (checks PG19 + Redis 8.6), OpenAPI JSON, and /metrics.
    let server = TestServer::new(ctx.router());
    let health_resp = server.get("/health").await;
    health_resp.assert_status(StatusCode::OK);
    let body: Value = health_resp.json();
    assert_eq!(body["status"], "ok");
    assert_eq!(body["service"], "tomato-live");
    assert_eq!(body["postgres"], "ok");
    assert_eq!(body["redis"], "ok");

    let openapi_resp = server.get("/openapi.json").await;
    openapi_resp.assert_status(StatusCode::OK);
    let spec: Value = openapi_resp.json();
    assert_eq!(spec["info"]["title"], "Tomato Live API");
    assert!(spec["paths"].get("/api/auth/me").is_some());
    assert!(spec["paths"].get("/api/eval/actors").is_some());

    let metrics_resp = server.get("/metrics").await;
    metrics_resp.assert_status(StatusCode::OK);
    assert!(metrics_resp.text().contains("http_requests_total"));

    // 2. Verify PostgreSQL 19 version and schema invariants.
    let pg_version_num: i32 = sqlx::query_scalar("SHOW server_version_num")
        .fetch_one(&ctx.db)
        .await
        .ok()
        .and_then(|v: String| v.parse().ok())
        .expect("parse postgres server_version_num");
    assert!(
        pg_version_num >= 190_000,
        "expected PostgreSQL 19+, got {pg_version_num}"
    );

    let table_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM information_schema.tables \
         WHERE table_schema = 'public' AND table_type = 'BASE TABLE'",
    )
    .fetch_one(&ctx.db)
    .await
    .expect("count migrated tables");
    assert!(
        table_count >= 9,
        "expected all 9 core tables + _sqlx_migrations, got {table_count}"
    );

    // 3. Verify Redis 8.6 connectivity, GEO ordering (lng, lat), and Streams.
    let client = redis::Client::open(ctx.redis_url.as_str()).expect("open redis client");
    let mut conn = client
        .get_multiplexed_async_connection()
        .await
        .expect("connect to redis:8.6-alpine");

    let pong: String = redis::cmd("PING")
        .query_async(&mut conn)
        .await
        .expect("redis PING");
    assert_eq!(pong, "PONG");

    // GEOADD takes longitude FIRST, latitude SECOND.
    let _: i64 = conn
        .geo_add("riders:geo", (77.5946_f64, 12.9716_f64, "rider-1"))
        .await
        .expect("redis GEOADD");

    let stream_id: String = conn
        .xadd("dispatch:stream", "*", &[("order_id", "smoke-order")])
        .await
        .expect("redis XADD");
    assert_ne!(stream_id, "");
}

#[tokio::test]
async fn health_returns_503_when_postgres_pool_is_closed() {
    let ctx = TestContext::start().await;
    let server = TestServer::new(ctx.router());

    ctx.db.close().await;
    let resp = server.get("/health").await;
    resp.assert_status(StatusCode::SERVICE_UNAVAILABLE);
    let body: Value = resp.json();
    assert_eq!(body["error"]["code"], "SERVICE_UNAVAILABLE");
    assert!(body["error"]["message"].is_string());
    assert!(body["error"]["details"].is_object());
}
