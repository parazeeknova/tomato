<p align="left">
  <img src="../.github/assets/tomato_header.svg" alt="Tomato Live — Real-time order dispatch" width="372">
</p>

# CONTEXT.md — Master Build Specification (Tomato Live)

> **Docs:** [README](../.github/README.md) · [Architecture](./architecture.md) · **Master Spec** · [Engineering Rules](../AGENTS.md)

Build the complete **Tomato Live** backend from scratch in Rust according to this specification and [`AGENTS.md`](../AGENTS.md). Do not skip any mandatory requirement, test hook, concurrency invariant, or bonus feature.

## 1. Tech Stack (Locked)

- **Language / Runtime:** Rust (Edition 2024), Tokio multi-threaded runtime
- **HTTP / SSE / OpenAPI:** `axum 0.8`, `tower-http`, `utoipa`, `utoipa-axum`, `utoipa-scalar` (mounted at `/docs`, raw JSON at `/openapi.json`)
- **Database:** PostgreSQL 19 (`postgres:19-alpine`), `sqlx` (`postgres`, `runtime-tokio`, `uuid`, `chrono`, `rust_decimal`, `macros`)
- **Cache / Geo / Queue / PubSub:** Redis 8.6 (`redis:8.6-alpine`), `redis` crate (`tokio-comp`, `connection-manager`, `streams`)
- **Auth & Crypto:** `jsonwebtoken` (HS256), `hmac`, `sha2`, `hex`, `subtle` (`ConstantTimeEq`)
- **Validation & Errors:** `validator`, `thiserror`, `serde`, `serde_json`
- **AI Support Model:** Meta **Muse Ember 1.1** (`muse-ember-1.1`) with deterministic fallback
- **Observability:** `tracing`, `tracing-subscriber` (colored `pretty`/`compact` in dev, `json` in prod), `sysinfo` CPU/memory collector, `metrics` + `metrics-exporter-prometheus` (`GET /metrics`), optional `tracing-opentelemetry` + `opentelemetry-otlp` traces & metrics (enabled via `--features otel` when `OTEL_EXPORTER_OTLP_ENDPOINT` is set)
- **HTTP Client (AI & Simulator):** `reqwest` (`json`, `rustls`)
- **Concurrency Helpers:** `dashmap`, `tokio-util` (`CancellationToken`), `tokio-stream`
- **Testing:** `cargo-nextest`, `axum-test`, `rstest`, `testcontainers`, `testcontainers-modules` (`postgres`, `redis`)
- **Builds:** `cargo-forge` compatible + `cargo-chef` multi-stage `Dockerfile` (`SQLX_OFFLINE=true`)

## 2. Database Schema (`migrations/0001_init.sql`)

Create all tables, enums/checks, and indexes in plain SQL:

1. **`users`**
   - `id UUID PRIMARY KEY DEFAULT gen_random_uuid()`
   - `role TEXT NOT NULL CHECK (role IN ('customer', 'restaurant', 'rider', 'admin'))`
   - `name TEXT NOT NULL`
   - `created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()`

2. **`restaurants`**
   - `id UUID PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE`
   - `lat DOUBLE PRECISION NOT NULL CHECK (lat BETWEEN -90 AND 90)`
   - `lng DOUBLE PRECISION NOT NULL CHECK (lng BETWEEN -180 AND 180)`

3. **`riders`**
   - `id UUID PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE`
   - `capacity INT NOT NULL DEFAULT 2 CHECK (capacity > 0)`
   - `active_order_count INT NOT NULL DEFAULT 0`
   - `CONSTRAINT chk_rider_capacity CHECK (active_order_count >= 0 AND active_order_count <= capacity)`

4. **`orders`**
   - `id UUID PRIMARY KEY DEFAULT gen_random_uuid()`
   - `customer_id UUID NOT NULL REFERENCES users(id)`
   - `restaurant_id UUID NOT NULL REFERENCES restaurants(id)`
   - `rider_id UUID NULL REFERENCES riders(id)`
   - `status TEXT NOT NULL CHECK (status IN ('PLACED','ACCEPTED','READY','PICKED_UP','DELIVERED','CANCELLED')) DEFAULT 'PLACED'`
   - `payment_status TEXT NOT NULL CHECK (payment_status IN ('PENDING','PAID','FAILED')) DEFAULT 'PENDING'`
   - `total DOUBLE PRECISION NOT NULL CHECK (total >= 0)`
   - `items JSONB NOT NULL DEFAULT '[]'::jsonb`
   - `pickup_lat DOUBLE PRECISION NOT NULL`, `pickup_lng DOUBLE PRECISION NOT NULL`
   - `dropoff_lat DOUBLE PRECISION NOT NULL`, `dropoff_lng DOUBLE PRECISION NOT NULL`
   - `batched BOOLEAN NOT NULL DEFAULT FALSE`
   - `placed_at TIMESTAMPTZ NOT NULL DEFAULT NOW()`
   - `accepted_at TIMESTAMPTZ NULL`, `ready_at TIMESTAMPTZ NULL`, `assigned_at TIMESTAMPTZ NULL`, `picked_up_at TIMESTAMPTZ NULL`, `delivered_at TIMESTAMPTZ NULL`, `cancelled_at TIMESTAMPTZ NULL`
   - Index: `CREATE INDEX idx_orders_ready_unassigned ON orders (ready_at) WHERE status = 'READY' AND rider_id IS NULL;`

5. **`order_events`**
   - `id BIGSERIAL PRIMARY KEY`, `order_id UUID NOT NULL REFERENCES orders(id) ON DELETE CASCADE`
   - `from_status TEXT NULL`, `to_status TEXT NOT NULL`, `actor_id UUID NULL`, `actor_role TEXT NULL`, `metadata JSONB NOT NULL DEFAULT '{}'::jsonb`, `created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()`
   - Index on `(order_id, created_at)`

6. **`idempotency_keys`**
   - `actor_id UUID NOT NULL`, `idempotency_key TEXT NOT NULL`, `request_hash TEXT NOT NULL`, `response_status INT NOT NULL`, `response_body JSONB NOT NULL`, `order_id UUID NOT NULL REFERENCES orders(id)`, `created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()`
   - `PRIMARY KEY (actor_id, idempotency_key)`

7. **`dispatch_offers`**
   - `id UUID PRIMARY KEY DEFAULT gen_random_uuid()`
   - `order_id UUID NOT NULL REFERENCES orders(id) ON DELETE CASCADE`
   - `rider_id UUID NOT NULL REFERENCES riders(id)`
   - `status TEXT NOT NULL CHECK (status IN ('PENDING','ACCEPTED','EXPIRED','REJECTED','CANCELLED')) DEFAULT 'PENDING'`
   - `attempt_number INT NOT NULL DEFAULT 1`
   - `expires_at TIMESTAMPTZ NOT NULL`
   - `created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()`
   - `responded_at TIMESTAMPTZ NULL`
   - **Critical Invariant Indexes:**
     - `CREATE UNIQUE INDEX uniq_accepted_offer_per_order ON dispatch_offers (order_id) WHERE status = 'ACCEPTED';`
     - `CREATE UNIQUE INDEX uniq_pending_offer_per_order ON dispatch_offers (order_id) WHERE status = 'PENDING';`
     - `CREATE INDEX idx_offers_rider_pending ON dispatch_offers (rider_id, expires_at) WHERE status = 'PENDING';`
     - `CREATE INDEX idx_offers_order_history ON dispatch_offers (order_id, rider_id);`

8. **`processed_webhooks`**
   - `event_id TEXT PRIMARY KEY`, `event_type TEXT NOT NULL`, `payload JSONB NOT NULL`, `processed_at TIMESTAMPTZ NOT NULL DEFAULT NOW()`

9. **`support_classifications`**
   - `id BIGSERIAL PRIMARY KEY`, `order_id UUID NOT NULL REFERENCES orders(id)`, `question TEXT NOT NULL`, `answer TEXT NOT NULL`, `delay_reason TEXT NOT NULL`, `facts_snapshot JSONB NOT NULL`, `created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()`

## 3. Exact Endpoint Specifications

### M1: Auth, Roles, Error Format, Eval Hook
- JWT Claims: `{ sub: Uuid, role: Role, exp: usize, iat: usize }`.
- Error JSON (all 4xx/5xx): `{"error": {"code": "...", "message": "...", "details": {}}}`.
- **`POST /api/eval/actors`** (404 if `ENABLE_EVAL_HOOKS != true`):
  - Input: `{"riders": n, "restaurants": n, "customers": n, "near": {"lat": f64, "lng": f64}, "rider_capacity": Option<i32> (default 2)}`
  - Creates users + restaurants (jittered 50–400m around `near`) + riders (with `capacity`).
  - Also seeds each rider into Redis `riders:geo` (jittered 50–400m around `near`) and `riders:heartbeat` (with `now_ms`) so they are immediately online and dispatchable.
  - Output: `{"riders": [{"id", "token", "capacity"}], "restaurants": [{"id", "token"}], "customers": [{"id", "token"}]}`.

### M2: Orders & State Machine
- **`POST /api/orders`** (`customer`, `admin`):
  - Requires `Idempotency-Key` header (400 if missing).
  - Body: `{"restaurant_id": Uuid, "items": [...], "total": Option<f64>, "dropoff": {"lat": f64, "lng": f64}}` (if `total` omitted, compute sum of `item.price * item.qty`; if `dropoff` omitted, default slightly offset from restaurant so minimal test payloads still succeed).
  - Use PG19 `ON CONFLICT (actor_id, idempotency_key) DO SELECT FOR UPDATE` (or advisory xact lock + upsert) to guarantee zero duplicate orders under concurrent identical requests. Mismatched body hash → `409 IDEMPOTENCY_CONFLICT`.
  - Returns `201 Created` (or stored status on replay) with top-level `id`, `status: "PLACED"`, `total`, `payment_status: "PENDING"`, `restaurant_id`, `customer_id`, `rider_id: null`.
- **`GET /api/orders/{id}`** (owning customer/restaurant, assigned rider, admin):
  - Returns full Order JSON (`id`, `status`, `total`, `payment_status`, `rider_id`, timestamps).
- **`POST /api/orders/{id}/status`** (`restaurant`, `rider`, `admin`, `customer` for cancel):
  - Body: `{"status": "ACCEPTED" | "READY" | "PICKED_UP" | "DELIVERED" | "CANCELLED"}`.
  - Enforce role ownership + transition matrix.
  - Reject `PLACED -> ACCEPTED` with `409 PAYMENT_REQUIRED` if `payment_status != 'PAID'`. (If already `ACCEPTED` and `PAID`, return `200 OK` idempotently.)
  - On `ACCEPTED -> READY`: commit DB, publish tracking event, and `XADD dispatch:stream * order_id <id>`.
  - On `PICKED_UP -> DELIVERED`: decrement `riders.active_order_count`, remove from Redis `rider:active_orders:{rider_id}`, publish tracking event.
  - On `-> CANCELLED` (only from `PLACED`, `ACCEPTED`, `READY`): cancel pending offers; if `rider_id IS NOT NULL`, decrement `riders.active_order_count` and remove from Redis active set.

### M3: Rider Locations
- **`POST /api/riders/{id}/location`** (`rider` self or `admin`):
  - Body: `{"lat": f64, "lng": f64, "speed_kmh": Option<f64>, "heading": Option<f64>}`. Validate lat/lng bounds.
  - Single Redis pipeline: `GEOADD riders:geo <lng> <lat> <id>`, `ZADD riders:heartbeat <now_ms> <id>`, `HSET rider:meta:<id> ...`.
  - Compute EMA speed from previous ping if `speed_kmh` omitted.
  - For every order in `rider:active_orders:<id>`, recompute ETA and `PUBLISH order:track:<order_id>`.
- Background offline sweeper every 5s removes riders with `heartbeat < now_ms - RIDER_OFFLINE_MS` from `riders:geo` and `riders:heartbeat`.

### M4: Concurrent Async Dispatch
- **`GET /api/riders/{id}/offers`** (`rider` self or `admin`):
  - Query `dispatch_offers WHERE rider_id = $1 AND status = 'PENDING' AND expires_at > NOW()`.
  - Return `{"offers": [{"offer_id": ..., "order_id": ...}]}`.
- **`POST /api/riders/{id}/offers/{offer_id}/accept`** (`rider` self or `admin`):
  - Execute exact lock-ordered transaction (`dispatch_offers` → `orders` → `riders`).
  - Reject expired (`expires_at <= NOW()`) with `409 OFFER_EXPIRED` (and mark `EXPIRED`), already assigned with `409 ORDER_ALREADY_ASSIGNED`, at capacity with `409 RIDER_AT_CAPACITY`.
  - On commit: `SADD rider:active_orders:{rider_id} {order_id}` and `PUBLISH order:track:{order_id}` (`RIDER_ASSIGNED`).
- **Dispatch Worker (`dispatch:stream` consumer group):**
  - Progressive radius search (`3 → 6 → 12 → 25 km`; starts at `5 km` during surge).
  - Read-time heartbeat filter (`<= RIDER_OFFLINE_MS`).
  - Exclude previously offered riders for this order; filter Postgres `active_order_count < capacity` and pending-offer cap.
  - Apply **Bonus 1 (Route Batching)** and **Bonus 2 (Surge-Aware Assignment)** scoring.
  - Insert `PENDING` offer with `expires_at = NOW() + OFFER_TIMEOUT_MS` and add to `dispatch:timeouts` ZSET.
  - If no candidate found, schedule retry in 3s.
- **Timeout Sweeper (500ms tick)** + **Reconciliation Sweeper (5s tick)**.

### M5: Live Tracking (SSE)
- **`GET /api/orders/{id}/track`** (Bearer header OR `?token=<jwt>`):
  - Headers: `Content-Type: text/event-stream`, `Cache-Control: no-cache, no-transform`, `X-Accel-Buffering: no`.
  - Send immediate snapshot event (`event: tracking_update`), subscribe to shared `DashMap` broadcast channel fed by single `PSUBSCRIBE order:track:*` task, emit 15s keep-alive comments.
  - Phase-aware Haversine (`* 1.35` road factor) + EMA speed (`clamp(12..40)`, default `22 km/h`) ETA.

### M6: Payment Webhook
- **`POST /api/payments/webhook`**:
  - Extract raw `Bytes`. Parse `X-Signature: t=<sec>,v1=<hex>`.
  - Reject `|now - t| > 300s` (`401`).
  - Verify `HMAC-SHA256(PAYMENT_WEBHOOK_SECRET, "{t}.{raw_body}")` via `subtle::ConstantTimeEq` (`401` on mismatch).
  - Dedupe `id` in `processed_webhooks` (`200` no-op on replay).
  - On `type == "payment.succeeded"`: set `payment_status = 'PAID'`, transition `PLACED → ACCEPTED`, log `order_events`, publish SSE update.

### M7: Grounded AI Support
- **`POST /api/support/ask`** (owner/assigned/admin):
  - Body: `{"order_id": Uuid, "question": String}`.
  - Run deterministic ops delay classifier (`ON_TIME`, `PAYMENT_PENDING`, `RESTAURANT_PREP_DELAY`, `NO_RIDER_AVAILABLE`, `RIDER_OFFLINE`, `RIDER_PICKUP_DELAY`, `TRANSIT_DELAY`, `CANCELLED`, `DELIVERED`).
  - If `LLM_API_KEY` present: execute tool-calling loop with 3 read-only tools (`get_order_state`, `get_live_tracking`, `get_dispatch_telemetry`) and strict anti-hallucination system prompt.
  - On missing key or upstream timeout/error: deterministic grounded response builder from the exact same tool outputs.
  - Persist to `support_classifications` and return `{"answer", "order_status", "eta_seconds", "delay_reason", "grounded_facts"}`.

### Bonus 3: Rate Limiting
- Redis Lua sliding-window middleware keyed by `jwt.sub` (fallback IP only for unauthenticated routes).
- Generous limits (`POST /location`: 120/min/rider; general API: 300/min/actor). Exempt `/api/eval/actors`, `/api/payments/webhook`, `/health`, `/docs`.
- Return `429 RATE_LIMITED` with `Retry-After`, `X-RateLimit-Limit`, `X-RateLimit-Remaining`.

## 4. Required Tests & Simulator (G1 & G2)

Write integration tests in `tests/integration/` backed by `testcontainers` (`postgres:19-alpine` + `redis:8.6-alpine`):
1. `test_auth_and_rbac` — missing/bad JWT (`401`), wrong role/owner (`403`), consistent error envelope.
2. `test_order_state_machine_matrix` — `rstest` covering all legal & illegal transitions, unpaid `PLACED -> ACCEPTED` rejection, cancellation decrementing rider capacity.
3. `test_idempotent_order_creation_race` — 10 concurrent `POST /api/orders` with same `Idempotency-Key` → 1 DB row, identical `order.id`; mismatched body → `409`.
4. `test_dispatch_double_assignment_race` — 20 concurrent accepts on same offer/order → exactly 1 `200`, 19 `409`, 1 assignment.
5. `test_dispatch_capacity_overflow_race` — rider with `capacity = 2` concurrently accepting 5 offers → exactly 2 `200`, 3 `409`, `active_order_count = 2`.
6. `test_offer_timeout_and_late_accept` — `OFFER_TIMEOUT_MS = 1000`, wait 1200ms, late accept returns `409 OFFER_EXPIRED`, second nearest rider receives new offer.
7. `test_offline_rider_excluded` — rider with stale heartbeat (> `RIDER_OFFLINE_MS`) skipped even when closest.
8. `test_payment_webhook_security` — invalid sig (`401`), tampered body (`401`), expired timestamp (`401`), duplicate `event_id` replay (`200`, single state mutation).
9. `test_sse_live_tracking_and_eta` — connect SSE, move rider closer, verify live events arrive and ETA decreases.
10. `test_ai_support_grounded` — verify answer reflects real DB state + accurate `delay_reason` for `PAYMENT_PENDING` and `NO_RIDER_AVAILABLE`.
11. `test_batching_surge_and_rate_limit` — verify batched 2nd order on nearby route, surge endpoint, and 429 headers.

**Simulator (`src/bin/simulate.rs`):**
- CLI flags: `--base-url`, `--riders` (100), `--orders` (300), `--duration-secs` (120).
- Runs full end-to-end load, opens sample SSE streams, drops 15% of offers to trigger timeouts, and prints a final pass/fail report with `p50`/`p95` dispatch latency and invariant checks.

## 5. Build Order

1. **Phase 1:** `Cargo.toml` (with strict `[lints]`), `rustfmt.toml`, `justfile`, `docker-compose.yml`, `Dockerfile`, `migrations/0001_init.sql`, `config.rs`, `error.rs`, `telemetry.rs`, `auth/`, `eval/`.
2. **Phase 2:** `orders/` (state machine + PG19 idempotency) + `payments/` (raw-body HMAC + dedupe).
3. **Phase 3:** `locations/` (Redis GEO + heartbeat + offline sweeper) + `dispatch/` (Streams worker + ZSET timeouts + atomic accept + reconciler + batching + surge).
4. **Phase 4:** `tracking/` (SSE + `PSUBSCRIBE` multiplexer + ETA) + `support/` (grounded tools + delay classifier + fallback) + `middleware/` (Redis Lua rate limiter).
5. **Phase 5:** `tests/integration/` (all 11 suites), `src/bin/simulate.rs`, `cargo sqlx prepare`, and final `just check` green.

<p align="center">
  <img src="../.github/assets/tomato_footer.svg" alt="Tomato Live" width="100%">
</p>
