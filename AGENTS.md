# AGENTS.md

Strict engineering standards for all code written in this repository. Follow every rule without exception.

## 1. Repository Layout

```text
├── Cargo.toml                  # Workspace/crate manifest + strict [lints]
├── rustfmt.toml
├── justfile                    # `just check`, `just test`, `just sim`
├── docker-compose.yml          # postgres:19-alpine, redis:8.6-alpine, api
├── Dockerfile                  # cargo-chef + SQLX_OFFLINE=true
├── migrations/                 # Plain SQLx migrations (constraints live here)
├── src/
│   ├── main.rs                 # Entrypoint, graceful shutdown, task supervision
│   ├── lib.rs                  # Router builder (shared with integration tests)
│   ├── config.rs               # Typed env config
│   ├── error.rs                # Unified AppError -> JSON envelope IntoResponse
│   ├── telemetry.rs            # tracing JSON + optional OTel OTLP layer
│   ├── auth/                   # JWT issue/verify, Role enum, AuthUser extractor
│   ├── eval/                   # POST /api/eval/actors (gated by ENABLE_EVAL_HOOKS)
│   ├── orders/                 # State machine, idempotency, CRUD routes
│   ├── payments/               # Raw-body HMAC webhook + dedupe
│   ├── locations/              # Redis GEO/heartbeat pipeline + offline sweeper
│   ├── dispatch/               # Streams worker, ZSET timeout sweeper, batching, surge
│   ├── tracking/               # SSE handler, PSUBSCRIBE multiplexer, ETA calculator
│   ├── support/                # Grounded tool-calling agent + delay classifier
│   ├── middleware/             # Redis Lua actor-keyed rate limiter
│   └── bin/
│       └── simulate.rs         # 100-rider / 300-order concurrency simulator
└── tests/
    └── integration/            # Testcontainers PG19 + Redis 8.6 test suite
```

## 2. Rust & Clippy Discipline

- Edition **2024**. Zero `unsafe` code (`unsafe_code = "forbid"`).
- **Zero panics in production paths:** `unwrap()`, `expect()`, `panic!()`, `todo!()`, `unimplemented!()`, `dbg!()`, `println!()`, `eprintln!()` are all `deny` in `Cargo.toml`. Propagate errors with `?` into `AppError`.
- Never swallow errors silently. Log with `tracing::error!` / `tracing::warn!` with structured fields (`order_id = %id`, `rider_id = %rider_id`).
- Keep functions small, cohesive, and single-purpose. No speculative abstractions or unused traits.

## 3. Axum 0.8 & OpenAPI Rules

- Use Axum 0.8 path parameter syntax: `/{id}`, `/{id}/offers/{offer_id}/accept` (never `/:id`).
- Register all routes via `utoipa_axum::router::OpenApiRouter` and annotate handlers with `#[utoipa::path(...)]` and DTOs with `#[derive(ToSchema)]` so `/docs` (Scalar) never drifts from live routes.
- Webhook handler (`POST /api/payments/webhook`) **must** extract `body: axum::body::Bytes` and verify HMAC-SHA256 over the raw bytes before `serde_json::from_slice`.
- All errors must serialize as:
  `{"error": {"code": "<SCREAMING_SNAKE_CASE>", "message": "<human readable>", "details": {...}}}`.

## 4. PostgreSQL 19 & SQLx Rules

- Use `sqlx` raw SQL (`query!` / `query_as!` or `query` / `query_as` with explicit types). Never introduce SeaORM or Diesel.
- Whenever schema or queries change, run `cargo sqlx prepare` so `.sqlx/` stays valid for `SQLX_OFFLINE=true` Docker builds.
- **Lock ordering is sacred:** Any transaction touching multiple core tables must lock in order `dispatch_offers` → `orders` → `riders`.
- **Never** write rider GPS pings to PostgreSQL.
- Put concurrency invariants (`CHECK`, partial `UNIQUE INDEX`) in SQL migrations, not just application code.

## 5. Redis 8.6 Rules

- **Coordinate order:** `GEOADD` and `GEOSEARCH` take **`longitude` first, `latitude` second**. Always double-check argument order.
- Pipeline multi-command operations (`GEOADD` + `ZADD` + `HSET`) into a single network round-trip.
- Never open a new Redis `SUBSCRIBE` connection per SSE client. All SSE clients subscribe to the shared in-memory `DashMap<Uuid, broadcast::Sender<TrackingEvent>>` fed by one `PSUBSCRIBE` task.

## 6. Non-Negotiable Contract Invariants

Do not alter these shapes, paths, or defaults:
1. `POST /api/eval/actors` body: `{"riders": n, "restaurants": n, "customers": n, "near": {"lat", "lng"}, "rider_capacity": 2}` → response: `{"riders": [{"id", "token", "capacity"}], "restaurants": [{"id", "token"}], "customers": [{"id", "token"}]}`.
2. `GET /api/riders/{id}/offers` → response: `{"offers": [{"offer_id", "order_id"}]}` (only `PENDING` and `expires_at > NOW()`).
3. `POST /api/payments/webhook` body: `{"id", "type": "payment.succeeded", "data": {"order_id", "amount"}}`, header: `X-Signature: t=<unix seconds>,v1=<hex HMAC-SHA256(secret, "<t>.<raw body>")>`, default secret `whsec_aiopen_r2_test`.
4. Order responses always include top-level `id`, `status`, and `total`.
5. OpenAPI docs served at `/docs`.

## 7. Verification Gate

Before declaring any task complete, run:
```bash
just check
```
Which executes:
1. `cargo fmt --all -- --check`
2. `cargo clippy --all-targets --all-features -- -D warnings`
3. `cargo nextest run`
