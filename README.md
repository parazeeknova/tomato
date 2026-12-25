<p align="left">
  <img src=".github/assets/tomato_header.svg" alt="Tomato Live — Real-time order dispatch" width="372">
</p>

[![CI](https://img.shields.io/github/actions/workflow/status/parazeeknova/tomato/ci.yml?style=flat-square&label=ci&color=2d6a4f&labelColor=2b1d1e)](https://github.com/parazeeknova/tomato/actions/workflows/ci.yml)
[![Container](https://img.shields.io/badge/ghcr.io-tomato-e63946?style=flat-square&labelColor=2b1d1e)](https://github.com/parazeeknova/tomato/pkgs/container/tomato)
[![Rust](https://img.shields.io/badge/rust-nightly%20%7C%202024-b51d2a?style=flat-square&labelColor=2b1d1e)](rust-toolchain.toml)
[![Postgres](https://img.shields.io/badge/postgres-19-e63946?style=flat-square&labelColor=2b1d1e)](compose.yaml)
[![Redis](https://img.shields.io/badge/redis-8.6-c1121f?style=flat-square&labelColor=2b1d1e)](compose.yaml)
[![AI](https://img.shields.io/badge/ai-muse--ember--1.1-52b788?style=flat-square&labelColor=2b1d1e)](ARCHITECTURE.md#8-grounded-ai-support--delay-classifier)
[![License: MIT](https://img.shields.io/badge/license-MIT-40916c?style=flat-square&labelColor=2b1d1e)](LICENSE)

**Tomato Live** is a high-concurrency food-delivery order dispatch and live tracking backend written in **Rust** (Edition 2024, Axum 0.8). It targets **50,000+ orders/day** in a single city with strict ACID dispatch guarantees—zero double assignments, hard rider capacity enforcement, sub-second geospatial matching, multiplexed real-time SSE tracking with rolling ETAs, signed payment webhooks, runtime observability, a lightweight operations dashboard with browser-local AI support chat, and grounded AI support powered by **Meta Muse Ember 1.1** (`muse-ember-1.1`).

<p align="center">
  <img src=".github/assets/tomato_bench_avg.svg" alt="Tomato Live Average Performance Snapshot — 4.58ms load_bench avg, 475 req/s, 82 MB VmRSS (mimalloc), 31% avg CPU, 7.19 MB Redis peak" width="100%">
</p>

<p align="center">
  <img src=".github/assets/tomato_table_tech_stack.svg" alt="Tomato Live Tech Stack — Rust 2024, Axum 0.8, PostgreSQL 19, Redis 8.6, Askama, htmx 2, Meta Muse Ember 1.1, Docker, Dokploy" width="100%">
</p>

---

## <img src=".github/assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> Live Deployment

Public deployment hosted on Dokploy (pulling `ghcr.io/parazeeknova/tomato:latest`) behind Cloudflare HTTPS. Works directly in an incognito window with no login required for public endpoints.

| Surface | Live URL | Local URL (`just run`) |
|---|---|---|
| **Operations Dashboard & AI Chat** | [tomatoapi.przknv.cc/](https://tomatoapi.przknv.cc/) | `http://localhost:8080/` |
| **Interactive OpenAPI Docs (Scalar)** | [tomatoapi.przknv.cc/docs](https://tomatoapi.przknv.cc/docs) | `http://localhost:8080/docs` |
| **OpenAPI 3.1 JSON Spec** | [tomatoapi.przknv.cc/openapi.json](https://tomatoapi.przknv.cc/openapi.json) | `http://localhost:8080/openapi.json` |
| **Health Check (PG19 + Redis 8.6)** | [tomatoapi.przknv.cc/health](https://tomatoapi.przknv.cc/health) | `http://localhost:8080/health` |
| **Prometheus Metrics** | [tomatoapi.przknv.cc/metrics](https://tomatoapi.przknv.cc/metrics) | `http://localhost:8080/metrics` |
| **Live Surge Telemetry** | [tomatoapi.przknv.cc/api/dispatch/surge](https://tomatoapi.przknv.cc/api/dispatch/surge) | `http://localhost:8080/api/dispatch/surge` |

> **Deployment flags active:** `ENABLE_EVAL_HOOKS=true`, `PAYMENT_WEBHOOK_SECRET=whsec_aiopen_r2_test`, `LLM_MODEL=muse-ember-1.1`.

---

## <img src=".github/assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> Feature Status

| ID | Requirement | Status | Implementation |
|---|---|---|---|
| **M1** | Auth & RBAC (`customer`, `restaurant`, `rider`, `admin`), JWT, validation, single error envelope | Done | `src/auth/mod.rs`, `src/error.rs` |
| **M2** | Order state machine (`PLACED → ACCEPTED → READY → PICKED_UP → DELIVERED` + cancel) & idempotent creation | Done | `src/orders/state_machine.rs`, `src/orders/mod.rs` |
| **M3** | Rider locations via Redis GEO pipeline (never writes GPS to PG) + 60s offline detection | Done | `src/locations/mod.rs` |
| **M4** | Async Redis Streams dispatch, 30s timeout cascade, zero double assignment, hard capacity | Done | `src/dispatch/mod.rs`, `migrations/0001_init.sql` |
| **M5** | Real-time SSE tracking (single shared `PSUBSCRIBE`) with rolling phase-aware ETA | Done | `src/tracking/mod.rs`, `src/locations/mod.rs` |
| **M6** | Signed HMAC-SHA256 payment webhook (raw bytes, `±300s` replay guard, idempotent dedupe, payment gate) | Done | `src/payments/mod.rs` |
| **M7** | Grounded AI support (`POST /api/support/ask`) with 3 read-only tool calls + delay classifier + fallback | Done | `src/support/mod.rs` |
| **G1** | Integration tests for dispatch races, capacity overflow, late accept, offline exclusion, webhooks, SSE | Done | `tests/integration/` (Testcontainers PG19 + Redis 8.6) |
| **G2** | Simulator script (`100` riders, `200`/`300` moving orders) + k6-style Rust `load_bench` | Done | `src/bin/simulate.rs`, `src/bin/load_bench.rs` |
| **Bonus** | Route-aware batching (2 orders/rider), surge-aware assignment, actor-keyed Redis Lua rate limiting | Done | `src/dispatch/scoring.rs`, `src/middleware/mod.rs` |
| **Extras** | Strict route allowlist (scanner blocker), security headers, 30s timeout, Askama + htmx 2 dashboard with browser-local M7 chat | Done | `src/lib.rs`, `src/dashboard/mod.rs` |

---

## <img src=".github/assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> Setup & Local Run

### <img src=".github/assets/tomato_icon.svg" width="13" height="13" align="absmiddle" alt=""> 1. Clone & Optional Tooling
```bash
git clone https://github.com/parazeeknova/tomato.git
cd tomato
./scripts/install_hooks.sh   # optional: installs cached snake_case, commit-msg, fmt, clippy & version-bump hooks
direnv allow                 # optional: loads flake.nix nightly Rust, wild/mold linker, sccache, just
```

### <img src=".github/assets/tomato_icon.svg" width="13" height="13" align="absmiddle" alt=""> 2. Run Locally (Single Command)
```bash
# Auto-starts PostgreSQL 19 + Redis 8.6 if needed, runs embedded SQLx migrations,
# and boots tomato_server with colored dev logs + runtime metrics snapshots
just run        # alias: just dev

# Or run the entire stack inside containers (PostgreSQL 19 + Redis 8.6 + API)
just dev_stack
```
Standalone helper recipes remain available: `just dev_up`, `just dev_down`, `just dev_logs`, `just migrate`, `just sqlx_prepare`.

### <img src=".github/assets/tomato_icon.svg" width="13" height="13" align="absmiddle" alt=""> 3. Environment Configuration (`.env.example`)
Tomato Live loads configuration in strict precedence order:
**process env** > **`.env`** (gitignored overrides, copied from [`.env.example`](.env.example)) > **`.env.development`** (safe committed defaults) > **typed defaults** in [`src/config.rs`](src/config.rs).

```bash
cp .env.example .env   # optional — only needed for LLM_API_KEY, OTel, or port overrides
```

| Variable | Default | Purpose |
|---|---|---|
| `DATABASE_URL` | `postgres://tomato:...@127.0.0.1:5432/tomato_live` | PostgreSQL 19 connection string |
| `REDIS_URL` | `redis://127.0.0.1:6379` | Redis 8.6 connection string |
| `JWT_SECRET` | dev default *(override in prod)* | HS256 JWT signing secret |
| `PAYMENT_WEBHOOK_SECRET` | `whsec_aiopen_r2_test` | HMAC-SHA256 secret for `POST /api/payments/webhook` |
| `ENABLE_EVAL_HOOKS` | `false` (`true` in dev & eval deploy) | Enables `POST /api/eval/actors` (`404` when `false`) |
| `DEMO_LOGIN_ENABLED` | mirrors `ENABLE_EVAL_HOOKS` | Enables `POST /api/auth/login` demo login for the dashboard AI chat |
| `DEMO_LOGIN_EMAIL` | `demo@tomato.live` | Demo customer login email shown on the dashboard login form |
| `DEMO_LOGIN_PASSWORD` | `tomato-demo-2026` | Demo customer login password shown on the dashboard login form |
| `OFFER_TIMEOUT_MS` | `30000` | Dispatch offer acceptance window |
| `RIDER_OFFLINE_MS` | `60000` | Rider heartbeat silence threshold |
| `LLM_MODEL` | `muse-ember-1.1` | Meta Muse Ember 1.1 model for `POST /api/support/ask` |
| `LLM_API_KEY` | *(unset)* | Optional; falls back deterministically when unset or upstream fails |
| `LOG_FORMAT` | `pretty` (dev) / `json` (prod) | `pretty`, `compact`, or `json` |
| `METRICS_LOG_INTERVAL_SECS` | `30` (dev) / `0` (prod, test) | Periodic runtime snapshot log interval |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | *(unset)* | Enables OTLP gRPC export when built with `--features otel` |

---

## <img src=".github/assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> Test Logins & Evaluation Quickstart

There is a single least-privilege demo customer login for the dashboard AI Support Chat (`demo@tomato.live` / `tomato-demo-2026` via `POST /api/auth/login`, enabled when `DEMO_LOGIN_ENABLED=true` — defaults to `ENABLE_EVAL_HOOKS`). For full multi-role testing (`rider`, `restaurant`, `customer`), signed HS256 JWTs are minted on demand via **`POST /api/eval/actors`**.

### <img src=".github/assets/tomato_icon.svg" width="13" height="13" align="absmiddle" alt=""> 1. Mint Test Actors & JWTs
```bash
BASE="https://tomatoapi.przknv.cc"

curl -sS -X POST "$BASE/api/eval/actors" \
  -H "Content-Type: application/json" \
  -d '{
    "riders": 2,
    "restaurants": 1,
    "customers": 1,
    "near": { "lat": 12.9716, "lng": 77.5946 },
    "rider_capacity": 2
  }' | jq .
```
Response shape:
```json
{
  "riders": [{ "id": "<uuid>", "token": "<jwt>", "capacity": 2 }],
  "restaurants": [{ "id": "<uuid>", "token": "<jwt>" }],
  "customers": [{ "id": "<uuid>", "token": "<jwt>" }]
}
```

### <img src=".github/assets/tomato_icon.svg" width="13" height="13" align="absmiddle" alt=""> 2. Create Order (Idempotent), Sign Payment Webhook & Ask AI Support
```bash
# Create order (requires customer JWT + Idempotency-Key)
ORDER_JSON=$(curl -sS -X POST "$BASE/api/orders" \
  -H "Authorization: Bearer $CUSTOMER_TOKEN" \
  -H "Idempotency-Key: $(uuidgen)" \
  -H "Content-Type: application/json" \
  -d "{\"restaurant_id\":\"$RESTAURANT_ID\",\"items\":[{\"name\":\"Masala Dosa\",\"qty\":1,\"price\":120.0}]}")
ORDER_ID=$(echo "$ORDER_JSON" | jq -r '.id')
TOTAL=$(echo "$ORDER_JSON" | jq -r '.total')

# Send signed payment.succeeded webhook (secret: whsec_aiopen_r2_test)
TS=$(date +%s)
BODY="{\"id\":\"evt_$(uuidgen | tr -d '-')\",\"type\":\"payment.succeeded\",\"data\":{\"order_id\":\"$ORDER_ID\",\"amount\":$TOTAL}}"
SIG=$(printf '%s.%s' "$TS" "$BODY" | openssl dgst -sha256 -hmac "whsec_aiopen_r2_test" -hex | awk '{print $2}')
curl -sS -X POST "$BASE/api/payments/webhook" \
  -H "Content-Type: application/json" \
  -H "X-Signature: t=$TS,v1=$SIG" \
  -d "$BODY" | jq .

# Ask grounded M7 AI support
curl -sS -X POST "$BASE/api/support/ask" \
  -H "Authorization: Bearer $CUSTOMER_TOKEN" \
  -H "Content-Type: application/json" \
  -d "{\"order_id\":\"$ORDER_ID\",\"question\":\"Where is my order?\"}" | jq .
```

### <img src=".github/assets/tomato_icon.svg" width="13" height="13" align="absmiddle" alt=""> Required Contracts & SSE Shape
- **`GET /api/riders/{id}/offers`**: returns `{"offers": [{"offer_id", "order_id"}]}` (strictly `PENDING` and `expires_at > NOW()`).
- **`POST /api/payments/webhook`**: verifies `X-Signature: t=<unix_sec>,v1=<hex HMAC-SHA256(secret, "<t>.<raw body>")>` over raw bytes with `±300s` replay window.
- **Order responses**: always include top-level `id`, `status`, and `total`.
- **`GET /api/orders/{id}/track` (SSE)**: accepts `Authorization: Bearer <jwt>` or `?token=<jwt>`; streams `event: tracking_update` JSON frames (`event_type`, `order_id`, `status`, `payment_status`, `rider_id`, `rider_location`, `speed_kmh`, `eta_seconds`, `timestamp`) with immediate snapshot and 15s keep-alive comments.
- **Error envelope**: `{"error": {"code": "<SCREAMING_SNAKE_CASE>", "message": "<human readable>", "details": {...}}}`.

---

## <img src=".github/assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> API Overview

| Method & Path | Auth / Role | Purpose |
|---|---|---|
| `GET /` | Public | Lightweight Askama + htmx 2 live dashboard + browser-local M7 AI support chat |
| `GET /health` | Public | PostgreSQL 19 & Redis 8.6 liveness probe |
| `GET /metrics` | Public | Prometheus runtime & HTTP metrics |
| `GET /docs` | Public | Scalar interactive OpenAPI UI (`/openapi.json` raw spec) |
| `GET /api/auth/me` | Bearer JWT | Validates token and returns actor ID + role |
| `POST /api/auth/login` | `DEMO_LOGIN_ENABLED` | Demo customer login (`demo@tomato.live` / `tomato-demo-2026`) for dashboard chat |
| `GET /api/orders` | Bearer JWT | Lists up to 25 recent role-scoped orders (newest first) |
| `POST /api/orders` | `customer`, `admin` | Idempotent order creation (`Idempotency-Key`) |
| `GET /api/orders/{id}` | Owner / assigned / `admin` | Order details, status, total, timestamps |
| `POST /api/orders/{id}/status` | `restaurant`, `rider`, `admin` | Guarded state transitions |
| `GET /api/orders/{id}/track` | Owner / assigned / `admin` | Live SSE stream (`tracking_update` + rolling ETA) |
| `POST /api/riders/{id}/location` | `rider` (self), `admin` | High-frequency GPS ping (Redis pipeline only, `120 req/min`) |
| `GET /api/riders/{id}/offers` | `rider` (self), `admin` | Active non-expired dispatch offers |
| `POST /api/riders/{id}/offers/{offer_id}/accept` | `rider` (self), `admin` | Lock-ordered atomic offer acceptance |
| `POST /api/payments/webhook` | HMAC (`X-Signature`) | Raw-body verified & deduplicated payment webhook |
| `POST /api/support/ask` | Owner / assigned / `admin` | Grounded Meta Muse Ember 1.1 tool-calling Q&A + `delay_reason` (`400 OFF_TOPIC_QUESTION` for queries the keyword/phrase guard classifies as off-topic) |
| `GET /api/dispatch/surge` | Public | Live demand/supply ratio & surge state |
| `POST /api/eval/actors` | `ENABLE_EVAL_HOOKS` | Seeds actors + JWTs near `{lat, lng}` |

---

## <img src=".github/assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> Verification & Load Testing

```bash
# Format, strict Clippy (--all-features), unit + Testcontainers integration tests
just check

# Individual checks
just test_unit
just test_integration
just deny

# 100-rider / 300-order concurrency simulator (use --orders 200 for the 200-order smoke run)
just sim --base-url https://tomatoapi.przknv.cc --riders 100 --orders 300 --duration-secs 120

# k6-style Rust HTTP ramp load benchmark
cargo run --release --bin load_bench -- --base-url https://tomatoapi.przknv.cc --vus 100 --duration-secs 20 --ramp-secs 5 --p95-ms 800 --max-error-rate 0.01
```

### <img src=".github/assets/tomato_icon.svg" width="13" height="13" align="absmiddle" alt=""> Live Load-Test Results (`https://tomatoapi.przknv.cc`)

<p align="center">
  <img src=".github/assets/tomato_table_live_load.svg" alt="Tomato Live Production Load-Test Results (https://tomatoapi.przknv.cc): k6 v2.4.0 40 VUs 40s 3,145 reqs 187 flows 0 errors 76.4 req/s med 202.6ms p95 606.2ms; simulate 100 riders 200 orders 200 placed 358 delivered 0 errors disp p50 2.3s p95 5.2s; load_bench 100 VUs 20s 3,258 reqs 0 errors 155.8 req/s p50 305ms p95 397ms p99 653ms. VPS /metrics avg (0 RTT): /offers 0.46ms, /location 0.65ms, /surge 0.48ms, /orders 2.31ms, /webhook 1.76ms, /accept 2.86ms, /track 1.81ms, 38.8 MB VmRSS, 6% CPU." width="100%">
</p>

---

## <img src=".github/assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> Benchmarks (10K Local Stress Run)

Measured on `--release` binaries (`tomato_server` `10M` with **`mimalloc`**, `simulate` `5.5M`, `load_bench` `5.4M`) against `postgres:19-alpine` and `redis:8.6-alpine` on a `4`-vCPU host across **20 waves × 500 orders** (`150` riders/wave, **`10,000` orders total**, **`255,750` HTTP requests**, `drop_rate=0.05`, `offer_timeout_ms=1500`) plus an isolated **100-VU `load_bench`** ramp run.

<p align="center">
  <img src=".github/assets/tomato_bench_runs.svg" alt="Tomato Live 10K Load Test — 10,000/10,000 Orders Delivered, 255.8k HTTP Requests, 0 5xx Errors" width="100%">
</p>

<p align="center">
  <img src=".github/assets/tomato_bench_latency.svg" alt="Tomato Live 10K Endpoint Latency — p50 and p90 Log-Scale Profile" width="100%">
</p>

<p align="center">
  <img src=".github/assets/tomato_bench_resources.svg" alt="Tomato Live 10K CPU and Memory Utilization — Peak 76% of 1 Core, 82 MB RSS (mimalloc), 7.19 MB Redis Peak" width="100%">
</p>

<p align="center">
  <img src=".github/assets/tomato_table_load_bench.svg" alt="Tomato Live load_bench 3D Summary — 100 VUs, 373 req/s, 4.58 ms avg, 11.34 ms p95, 0 errors" width="100%">
</p>

<p align="center">
  <img src=".github/assets/tomato_table_endpoints.svg" alt="Tomato Live 10K Endpoint Latency 3D Matrix — 255,750 requests, 0 HTTP 5xx" width="100%">
</p>

<p align="center">
  <img src=".github/assets/tomato_table_invariants.svg" alt="Tomato Live ACID Invariants and Resource Footprint 3D Matrix — 10,000/10,000 delivered, 0 violations, 81.7 MB peak VmRSS" width="100%">
</p>

---

## <img src=".github/assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> AI Support (Feature M7)
- **Model:** **Meta Muse Ember 1.1** (`muse-ember-1.1`) via OpenAI-compatible `POST https://api.meta.ai/v1/chat/completions`.
- **Grounding:** Enforces calling all 3 read-only tools (`get_order_state`, `get_live_tracking`, `get_dispatch_telemetry`) before emitting an answer. Output is paired with a deterministic ops `delay_reason` classifier and logged to `support_classifications`.
- **Reliability:** Bounded by a `15s` per-call timeout and `20s` total budget (`src/support/mod.rs`); falls back to a deterministic renderer when `LLM_API_KEY` is unset or upstream times out, so statuses are never invented.
- **Browser chat privacy:** The `/` dashboard chat calls `/api/support/ask` directly and persists conversation history solely in browser `localStorage`.

---

## <img src=".github/assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> Documentation

| Document | Purpose |
|---|---|
| **[ARCHITECTURE.md](ARCHITECTURE.md)** | System diagram, full PostgreSQL ER model, Redis keys, race sequence diagram, state machine, and engineering trade-offs |
| **[AGENTS.md](AGENTS.md)** | Strict Rust/Clippy rules, naming conventions, commit format, cached hooks, and CI standards |
| **[.env.example](.env.example)** | Minimal override template for local secrets & ports |
| **[LICENSE](LICENSE)** | MIT License |

<p align="center">
  <img src=".github/assets/tomato_footer.svg" alt="Tomato Live" width="100%">
</p>
