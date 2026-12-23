# Tomato Live

High-concurrency order dispatch and live delivery tracking backend built in Rust. Designed for 50,000+ orders/day in a single city with strict ACID dispatch invariants (zero double assignment, strict rider capacity enforcement), sub-second geospatial matching, real-time SSE tracking with rolling ETAs, signed payment webhooks, and grounded AI support.

## Stack

| Layer | Technology |
|---|---|
| **HTTP / SSE / OpenAPI** | Rust (Edition 2024), Axum 0.8, Tower-HTTP, `utoipa` + Scalar (`/docs`) |
| **Primary Store** | PostgreSQL 19 + `sqlx` (compile-time checked SQL, explicit row locking) |
| **Geo / Queue / PubSub** | Redis 8.6 (GEO, Sorted Sets, Streams, Pub/Sub, Lua rate limiting) |
| **Observability** | `tracing` (JSON stdout) + optional OpenTelemetry OTLP exporter |
| **Testing & Load** | `cargo-nextest`, `axum-test`, `rstest`, `testcontainers`, custom Rust simulator |
| **Builds** | `cargo-forge` (cross-platform release) + `cargo-chef` multi-stage Docker |

## Quick Start

### Docker Compose (Recommended)
```bash
cp .env.example .env
docker compose up --build
```
API listens on `http://localhost:8080`. Interactive OpenAPI docs are served at `http://localhost:8080/docs` (raw spec at `/openapi.json`).

### Local Development
```bash
# Start Postgres 19 + Redis 8.6 only
docker compose up -d postgres redis

# Run migrations and start the server (API + dispatch worker + sweepers)
sqlx migrate run
cargo run --bin tomato-server
```

## Environment Variables

| Variable | Required | Default | Description |
|---|---|---|---|
| `DATABASE_URL` | Yes | — | PostgreSQL 19 connection string |
| `REDIS_URL` | Yes | — | Redis 8.6 connection string |
| `JWT_SECRET` | Yes | — | HS256 signing secret for actor JWTs |
| `PAYMENT_WEBHOOK_SECRET` | Yes | `whsec_aiopen_r2_test` | HMAC-SHA256 secret for `/api/payments/webhook` |
| `ENABLE_EVAL_HOOKS` | No | `false` | Set `true` to expose `POST /api/eval/actors` |
| `OFFER_TIMEOUT_MS` | No | `30000` | Dispatch offer acceptance window (ms) |
| `RIDER_OFFLINE_MS` | No | `60000` | Silence threshold before a rider is marked offline |
| `LLM_API_KEY` | No | — | API key for `/api/support/ask` (falls back deterministically if unset) |
| `LLM_MODEL` | No | `gemini-2.5-flash` | Model used for grounded tool-calling support |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | No | — | Optional OTLP gRPC/HTTP endpoint for traces |
| `PORT` | No | `8080` | HTTP bind port |

## API Contract

All endpoints return JSON. Errors follow one envelope:
```json
{
  "error": {
    "code": "INVALID_STATE_TRANSITION",
    "message": "Cannot transition order from DELIVERED to CANCELLED",
    "details": {}
  }
}
```

### Core Endpoints

| Method & Path | Auth Role | Notes |
|---|---|---|
| `GET /docs` | Public | Scalar interactive OpenAPI documentation |
| `GET /health` | Public | Checks Postgres + Redis connectivity |
| `POST /api/orders` | `customer`, `admin` | Requires `Idempotency-Key` header. Returns `{ id, status, total, ... }` |
| `GET /api/orders/:id` | Owner / Assigned / `admin` | Returns order state, `total`, assigned rider, and timestamps |
| `POST /api/orders/:id/status` | `restaurant`, `rider`, `admin` | Enforces legal state machine transitions & role ownership |
| `GET /api/orders/:id/track` | Owner / Assigned / `admin` | **SSE stream** (`Authorization: Bearer` or `?token=`) |
| `POST /api/riders/:id/location` | `rider` (self), `admin` | High-frequency GPS ping (`lat`, `lng`, optional `speed_kmh`, `heading`) |
| `GET /api/riders/:id/offers` | `rider` (self), `admin` | Returns `{"offers": [{"offer_id", "order_id"}]}` (active non-expired only) |
| `POST /api/riders/:id/offers/:offerId/accept` | `rider` (self), `admin` | Atomic lock-ordered acceptance; rejects expired/assigned/over-capacity |
| `POST /api/payments/webhook` | Signed (`X-Signature`) | Verifies `t=<sec>,v1=<hmac>` over raw body; idempotent by `id` |
| `POST /api/support/ask` | Owner / Assigned / `admin` | Tool-grounded order status/delay Q&A + ops `delay_reason` |
| `GET /api/ops/surge` | `admin` | Live city demand/supply ratio and surge state |
| `POST /api/eval/actors` | Public (if `ENABLE_EVAL_HOOKS=true`) | Seeds riders, restaurants, customers with JWTs near `{lat, lng}` |

### Live Tracking (SSE)

Connect to `GET /api/orders/:id/track` with `Accept: text/event-stream`.
- Emits an immediate `tracking_update` snapshot on connect.
- Streams real-time `tracking_update` events on every status change and 5-second rider GPS ping:
```text
event: tracking_update
data: {"order_id":"...","status":"PICKED_UP","rider_id":"...","rider_location":{"lat":12.9716,"lng":77.5946},"eta_seconds":420,"distance_km":2.1,"timestamp":"2026-12-23T10:00:00Z"}
```
- Sends `: keep-alive` comments every 15s and sets `X-Accel-Buffering: no` / `Cache-Control: no-cache` so reverse proxies do not buffer events.

## Testing & Load Simulation

```bash
# Format, strict Clippy lints, and full integration suite (Testcontainers PG19 + Redis 8.6)
just check

# Run tests only
cargo nextest run

# Run the 100-rider / 300-order concurrency simulator (2-minute stress run)
cargo run --release --bin simulate -- --base-url http://localhost:8080 --riders 100 --orders 300 --duration-secs 120
```

The simulator bootstraps actors via `/api/eval/actors`, streams 5-second GPS movement for 100 riders, creates 300 idempotent orders, fires signed payment webhooks, intentionally drops 15% of offers to exercise 30s timeout cascades, subscribes to live SSE streams, and verifies `0` double assignments and `0` capacity violations.

## Architecture & Engineering Notes

See [`ARCHITECTURE.md`](./ARCHITECTURE.md) for the full breakdown of database lock ordering, PostgreSQL 19 concurrency primitives, Redis Streams dispatch, SSE multiplexing, ETA math, and bonus subsystems (route batching, surge-aware dispatch, and actor-keyed sliding-window rate limiting).
