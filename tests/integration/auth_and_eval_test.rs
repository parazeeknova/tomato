use std::collections::HashSet;

use axum::Router;
use axum::extract::Path;
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderValue, StatusCode};
use axum::routing::get;
use axum_test::TestServer;
use futures::future::join_all;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde_json::{Value, json};
use tomato::auth::{AuthUser, Claims, Role, issue_token, issue_token_with_ttl, unix_now_secs};
use tomato::build_router;
use tomato::error::AppError;
use uuid::Uuid;

use crate::test_helpers::TestContext;

fn assert_error_envelope(body: &Value, expected_code: &str) {
    let err = body.get("error").expect("response must have .error object");
    assert_eq!(err["code"], expected_code, "full body: {body}");
    assert!(err["message"].is_string(), "missing error.message: {body}");
    assert!(err["details"].is_object(), "missing error.details: {body}");
}

fn rbac_test_router(ctx: &TestContext) -> Router {
    let rbac_routes = Router::new()
        .route(
            "/test/admin-only",
            get(|user: AuthUser| async move {
                user.require_roles(&[Role::Admin])?;
                Ok::<_, AppError>("ok")
            }),
        )
        .route(
            "/test/riders/{id}/self",
            get(|user: AuthUser, Path(id): Path<Uuid>| async move {
                user.require_self_or_admin(id)?;
                Ok::<_, AppError>("ok")
            }),
        )
        .with_state(ctx.state());

    build_router(ctx.state()).merge(rbac_routes)
}

#[tokio::test]
async fn test_auth_rejects_bad_tokens_and_smuggling() {
    let ctx = TestContext::start().await;
    let server = TestServer::new(rbac_test_router(&ctx));
    let secret = ctx.config.jwt_secret.as_str();

    // Missing auth -> 401 MISSING_AUTH with consistent envelope.
    let resp = server.get("/api/auth/me").await;
    resp.assert_status(StatusCode::UNAUTHORIZED);
    assert_error_envelope(&resp.json(), "MISSING_AUTH");

    let id = Uuid::new_v4();
    let expired = issue_token_with_ttl(id, Role::Customer, secret, unix_now_secs() - 300, 60)
        .expect("issue expired");
    let wrong_secret = issue_token(id, Role::Customer, "wrong_secret_1234567890_abcdef")
        .expect("issue wrong secret");
    let hs512_key = EncodingKey::from_secret(secret.as_bytes()).expect("hs512 key");
    let hs512_claims = Claims {
        sub: id,
        role: Role::Admin,
        iat: unix_now_secs(),
        exp: unix_now_secs() + 600,
    };
    let hs512 = encode(&Header::new(Algorithm::HS512), &hs512_claims, &hs512_key).expect("hs512");
    let alg_none = "eyJhbGciOiJub25lIiwidHlwIjoiSldUIn0.\
                    eyJzdWIiOiIwMDAwMDAwMC0wMDAwLTAwMDAtMDAwMC0wMDAwMDAwMDAwMDEiLCJyb2xlIjoiYWRtaW4iLCJpYXQiOjE3MDAwMDAwMDAsImV4cCI6OTk5OTk5OTk5OX0.";

    for (hdr, expected_code) in [
        ("Basic dXNlcjpwYXNz".to_owned(), "INVALID_TOKEN"),
        ("Bearer".to_owned(), "INVALID_TOKEN"),
        ("Bearer   ".to_owned(), "INVALID_TOKEN"),
        ("Bearer a b".to_owned(), "INVALID_TOKEN"),
        (format!("Bearer {wrong_secret}"), "INVALID_TOKEN"),
        (format!("Bearer {hs512}"), "INVALID_TOKEN"),
        (format!("Bearer {alg_none}"), "INVALID_TOKEN"),
        (format!("Bearer {expired}"), "TOKEN_EXPIRED"),
    ] {
        let resp = server
            .get("/api/auth/me")
            .add_header(AUTHORIZATION, HeaderValue::from_str(&hdr).expect("header"))
            .await;
        resp.assert_status(StatusCode::UNAUTHORIZED);
        assert_error_envelope(&resp.json(), expected_code);
    }

    // Valid token in query string works (for SSE clients).
    let valid_customer = issue_token(id, Role::Customer, secret).expect("issue customer");
    let resp = server
        .get(&format!("/api/auth/me?token={valid_customer}"))
        .await;
    resp.assert_status(StatusCode::OK);
    let me: Value = resp.json();
    assert_eq!(me["id"], id.to_string());
    assert_eq!(me["role"], "customer");

    // Smuggling defense: bad Authorization header + valid ?token= must STILL return 401.
    let resp = server
        .get(&format!("/api/auth/me?token={valid_customer}"))
        .add_header(AUTHORIZATION, HeaderValue::from_static("Bearer invalid"))
        .await;
    resp.assert_status(StatusCode::UNAUTHORIZED);
    assert_error_envelope(&resp.json(), "INVALID_TOKEN");

    // Empty and duplicate ?token= rejected.
    for path in [
        "/api/auth/me?token=".to_owned(),
        format!("/api/auth/me?token={valid_customer}&token={valid_customer}"),
    ] {
        let resp = server.get(&path).await;
        resp.assert_status(StatusCode::UNAUTHORIZED);
        assert_error_envelope(&resp.json(), "INVALID_TOKEN");
    }
}

#[tokio::test]
async fn test_rbac_enforces_roles_and_ownership() {
    let ctx = TestContext::start().await;
    let server = TestServer::new(rbac_test_router(&ctx));
    let secret = ctx.config.jwt_secret.as_str();

    let customer_id = Uuid::new_v4();
    let admin_id = Uuid::new_v4();
    let rider_id = Uuid::new_v4();
    let other_rider_id = Uuid::new_v4();

    let customer_tok = issue_token(customer_id, Role::Customer, secret).expect("customer token");
    let admin_tok = issue_token(admin_id, Role::Admin, secret).expect("admin token");
    let rider_tok = issue_token(rider_id, Role::Rider, secret).expect("rider token");

    let auth_header = |tok: &str| HeaderValue::from_str(&format!("Bearer {tok}")).expect("hdr");

    // Non-admin rejected from admin-only route with 403.
    let resp = server
        .get("/test/admin-only")
        .add_header(AUTHORIZATION, auth_header(&customer_tok))
        .await;
    resp.assert_status(StatusCode::FORBIDDEN);
    assert_error_envelope(&resp.json(), "FORBIDDEN");

    // Admin allowed on admin-only route.
    let resp = server
        .get("/test/admin-only")
        .add_header(AUTHORIZATION, auth_header(&admin_tok))
        .await;
    resp.assert_status(StatusCode::OK);

    // Rider allowed on own resource, forbidden on another rider's resource.
    let resp = server
        .get(&format!("/test/riders/{rider_id}/self"))
        .add_header(AUTHORIZATION, auth_header(&rider_tok))
        .await;
    resp.assert_status(StatusCode::OK);

    let resp = server
        .get(&format!("/test/riders/{other_rider_id}/self"))
        .add_header(AUTHORIZATION, auth_header(&rider_tok))
        .await;
    resp.assert_status(StatusCode::FORBIDDEN);
    assert_error_envelope(&resp.json(), "FORBIDDEN");

    // Admin allowed on any rider resource.
    let resp = server
        .get(&format!("/test/riders/{other_rider_id}/self"))
        .add_header(AUTHORIZATION, auth_header(&admin_tok))
        .await;
    resp.assert_status(StatusCode::OK);
}

#[tokio::test]
async fn test_auth_fuzz_malformed_inputs_never_500() {
    let ctx = TestContext::start().await;
    let server = TestServer::new(ctx.router());

    let mut state: u64 = 0xDEAD_BEEF_CAFE_BABE;
    let mut next_u64 = || {
        // Deterministic xorshift64* PRNG for reproducible CI fuzzing.
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        state.wrapping_mul(0x2545_F491_4F6C_DD1D)
    };

    let header_alphabet = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789.-_=+/: ";
    let query_alphabet = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789.-_~";
    for i in 0..64 {
        let alphabet = if i % 2 == 0 {
            header_alphabet.as_slice()
        } else {
            query_alphabet.as_slice()
        };
        let len = usize::try_from(next_u64() % 96).expect("len fits usize");
        let mut s = String::with_capacity(len);
        for _ in 0..len {
            let idx = usize::try_from(next_u64() % (alphabet.len() as u64)).expect("idx");
            s.push(alphabet[idx] as char);
        }

        let resp = if i % 2 == 0 {
            let hdr_str = format!("Bearer {s}");
            if let Ok(hdr) = HeaderValue::from_str(&hdr_str) {
                server
                    .get("/api/auth/me")
                    .add_header(AUTHORIZATION, hdr)
                    .await
            } else {
                continue;
            }
        } else if s.is_empty() {
            server.get("/api/auth/me?token=").await
        } else {
            server.get(&format!("/api/auth/me?token={s}")).await
        };

        assert_eq!(
            resp.status_code(),
            StatusCode::UNAUTHORIZED,
            "fuzz input #{i} ('{s}') returned unexpected status {}",
            resp.status_code()
        );
        let body: Value = resp.json();
        assert!(body["error"]["code"].is_string());
    }
}

#[tokio::test]
async fn test_eval_actors_disabled_returns_404() {
    let ctx = TestContext::start().await;
    let server = TestServer::new(build_router(ctx.state_with_eval(false)));

    let resp = server
        .post("/api/eval/actors")
        .json(&json!({
            "riders": 1,
            "restaurants": 1,
            "customers": 1,
            "near": { "lat": 12.9716, "lng": 77.5946 }
        }))
        .await;

    resp.assert_status(StatusCode::NOT_FOUND);
    assert_error_envelope(&resp.json(), "NOT_FOUND");

    // Disabled hooks must return 404 BEFORE JSON extraction, even for `{}` or malformed JSON.
    for body in ["{}", "{not-json"] {
        let resp = server
            .post("/api/eval/actors")
            .content_type("application/json")
            .bytes(body.as_bytes().to_vec().into())
            .await;
        resp.assert_status(StatusCode::NOT_FOUND);
        assert_error_envelope(&resp.json(), "NOT_FOUND");
    }

    // Enabled hooks must return 400 JSON envelope (not Axum plain-text 422) for `{}` / invalid
    // JSON.
    let enabled_server = TestServer::new(build_router(ctx.state_with_eval(true)));
    for body in ["{}", "{not-json"] {
        let resp = enabled_server
            .post("/api/eval/actors")
            .content_type("application/json")
            .bytes(body.as_bytes().to_vec().into())
            .await;
        resp.assert_status(StatusCode::BAD_REQUEST);
        assert_error_envelope(&resp.json(), "INVALID_PAYLOAD");
    }

    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(&ctx.db)
        .await
        .expect("count users");
    assert_eq!(count, 0);
}

#[tokio::test]
async fn test_eval_actors_contract_postgres_and_redis_seeding() {
    let ctx = TestContext::start().await;
    let server = TestServer::new(ctx.router());
    let center_lat = 12.9716_f64;
    let center_lng = 77.5946_f64;

    let resp = server
        .post("/api/eval/actors")
        .json(&json!({
            "riders": 3,
            "restaurants": 2,
            "customers": 4,
            "near": { "lat": center_lat, "lng": center_lng },
            "rider_capacity": 3
        }))
        .await;

    resp.assert_status(StatusCode::OK);
    let body: Value = resp.json();
    let riders = body["riders"].as_array().expect("riders array");
    let restaurants = body["restaurants"].as_array().expect("restaurants array");
    let customers = body["customers"].as_array().expect("customers array");
    assert_eq!(riders.len(), 3);
    assert_eq!(restaurants.len(), 2);
    assert_eq!(customers.len(), 4);

    let mut conn = ctx.redis.clone();

    // Every rider has exact contract shape, valid JWT, Postgres row, and Redis GEO/heartbeat/meta.
    for r in riders {
        let id = Uuid::parse_str(r["id"].as_str().expect("rider id")).expect("uuid");
        let token = r["token"].as_str().expect("rider token");
        assert_eq!(r["capacity"], 3);

        // Verify JWT via live endpoint.
        let me_resp = server
            .get("/api/auth/me")
            .add_header(
                AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {token}")).expect("hdr"),
            )
            .await;
        me_resp.assert_status(StatusCode::OK);
        assert_eq!(me_resp.json::<Value>()["role"], "rider");

        // Verify Postgres row.
        let (cap, active): (i32, i32) =
            sqlx::query_as("SELECT capacity, active_order_count FROM riders WHERE id = $1")
                .bind(id)
                .fetch_one(&ctx.db)
                .await
                .expect("rider row");
        assert_eq!(cap, 3);
        assert_eq!(active, 0);

        // Verify Redis GEO coordinates (longitude FIRST, latitude SECOND).
        let pos: Vec<Option<(f64, f64)>> = redis::cmd("GEOPOS")
            .arg("riders:geo")
            .arg(id.to_string())
            .query_async(&mut conn)
            .await
            .expect("GEOPOS");
        let (lng, lat) = pos[0].expect("rider present in riders:geo");
        assert!((lng - center_lng).abs() < 0.01, "lng mismatch: {lng}");
        assert!((lat - center_lat).abs() < 0.01, "lat mismatch: {lat}");

        // Verify heartbeat score is present and recent.
        let score: Option<f64> = redis::cmd("ZSCORE")
            .arg("riders:heartbeat")
            .arg(id.to_string())
            .query_async(&mut conn)
            .await
            .expect("ZSCORE");
        assert!(score.is_some());

        // Verify metadata hash exists.
        let speed: Option<String> = redis::cmd("HGET")
            .arg(format!("rider:meta:{id}"))
            .arg("speed_kmh")
            .query_async(&mut conn)
            .await
            .expect("HGET speed_kmh");
        assert!(speed.is_some());
    }

    // Verify default capacity = 2 when omitted & Redis max-lat/antimeridian edge case succeeds.
    let edge_resp = server
        .post("/api/eval/actors")
        .json(&json!({
            "riders": 1,
            "restaurants": 1,
            "customers": 0,
            "near": { "lat": 85.051_128_78, "lng": 179.9999 }
        }))
        .await;
    edge_resp.assert_status(StatusCode::OK);
    assert_eq!(edge_resp.json::<Value>()["riders"][0]["capacity"], 2);

    // Invalid payloads rejected with 400 VALIDATION_ERROR and zero extra rows committed.
    let before_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(&ctx.db)
        .await
        .expect("count before");

    for bad_payload in [
        json!({"riders": 1, "near": {"lat": 90.0, "lng": 0.0}}),
        json!({"riders": 1, "near": {"lat": 91.0, "lng": 0.0}}),
        json!({"riders": 1, "near": {"lat": 0.0, "lng": -181.0}}),
        json!({"riders": 1, "near": {"lat": 12.0, "lng": 77.0}, "rider_capacity": 0}),
        json!({"riders": 501, "near": {"lat": 12.0, "lng": 77.0}}),
    ] {
        let resp = server.post("/api/eval/actors").json(&bad_payload).await;
        resp.assert_status(StatusCode::BAD_REQUEST);
        assert_error_envelope(&resp.json(), "VALIDATION_ERROR");
    }

    let after_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(&ctx.db)
        .await
        .expect("count after");
    assert_eq!(before_count, after_count);
}

#[tokio::test]
async fn test_eval_actors_concurrent_seeding_race() {
    let ctx = TestContext::start().await;
    let server = std::sync::Arc::new(TestServer::new(ctx.router()));

    let tasks = (0..12).map(|_| {
        let srv = std::sync::Arc::clone(&server);
        async move {
            let resp = srv
                .post("/api/eval/actors")
                .json(&json!({
                    "riders": 5,
                    "restaurants": 2,
                    "customers": 3,
                    "near": { "lat": 12.9716, "lng": 77.5946 }
                }))
                .await;
            resp.assert_status(StatusCode::OK);
            resp.json::<Value>()
        }
    });

    let results = join_all(tasks).await;
    let mut rider_ids = HashSet::new();
    for body in &results {
        for r in body["riders"].as_array().expect("riders") {
            let id = r["id"].as_str().expect("id").to_owned();
            assert!(rider_ids.insert(id), "duplicate rider id generated");
        }
    }
    assert_eq!(rider_ids.len(), 60);

    let db_riders: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM riders")
        .fetch_one(&ctx.db)
        .await
        .expect("count riders");
    assert_eq!(db_riders, 60);

    let mut conn = ctx.redis.clone();
    let geo_count: i64 = redis::cmd("ZCARD")
        .arg("riders:geo")
        .query_async(&mut conn)
        .await
        .expect("ZCARD riders:geo");
    assert_eq!(geo_count, 60);
}
