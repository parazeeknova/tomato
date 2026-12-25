<p align="left">
  <img src="./assets/tomato_header.svg" alt="Tomato Live — Real-time order dispatch" width="372">
</p>

[![CI](https://img.shields.io/github/actions/workflow/status/parazeeknova/tomato/ci.yml?style=flat-square&label=ci&color=2d6a4f&labelColor=2b1d1e)](https://github.com/parazeeknova/tomato/actions/workflows/ci.yml)
[![Container](https://img.shields.io/badge/ghcr.io-tomato-e63946?style=flat-square&labelColor=2b1d1e)](https://github.com/parazeeknova/tomato/pkgs/container/tomato)
[![Rust](https://img.shields.io/badge/rust-nightly%20%7C%202024-b51d2a?style=flat-square&labelColor=2b1d1e)](../rust-toolchain.toml)
[![Postgres](https://img.shields.io/badge/postgres-19-e63946?style=flat-square&labelColor=2b1d1e)](../compose.yaml)
[![Redis](https://img.shields.io/badge/redis-8.6-c1121f?style=flat-square&labelColor=2b1d1e)](../compose.yaml)
[![AI](https://img.shields.io/badge/ai-muse--ember--1.1-52b788?style=flat-square&labelColor=2b1d1e)](#api-overview)
[![License: MIT](https://img.shields.io/badge/license-MIT-40916c?style=flat-square&labelColor=2b1d1e)](../LICENSE)

**Tomato Live** is a high-concurrency food-delivery order dispatch and live tracking backend written in **Rust** (Edition 2024, Axum 0.8). It is engineered for **50,000+ orders/day** in a single city with strict ACID dispatch guarantees—zero double assignments, hard rider capacity enforcement, sub-second geospatial matching, multiplexed real-time SSE tracking with rolling ETAs, signed payment webhooks, runtime observability (colored dev logs, CPU/RAM metrics, Prometheus `/metrics`, OpenTelemetry OTLP), and grounded AI customer support powered by **Meta Muse Ember 1.1** (`muse-ember-1.1`).

<p align="center">
  <img src="./assets/tomato_bench_avg.svg" alt="Tomato Live Average Performance Snapshot — 4.58ms load_bench avg, 475 req/s, 82 MB VmRSS (mimalloc), 31% avg CPU, 7.19 MB Redis peak" width="640">
</p>

---

## <img src="./assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> How It Works

```mermaid
flowchart TB
    subgraph Actors["Actors & External Events"]
        direction LR
        Cust["Customers (HTTP / SSE)"]
        Rest["Restaurants (HTTP)"]
        Rider["Riders (GPS 5s / Offers)"]
        Pay["Payment Provider (HMAC-SHA256)"]
    end

    subgraph Edge["tomato_server — Axum 0.8 · mimalloc · TCP_NODELAY"]
        direction TB
        MW["Middleware: Request-ID · Trace · Metrics · Rate Limiter (Redis Lua)"]
        Auth["Single-Pass JWT Auth + RBAC"]
        Routes["Orders · Dispatch · Locations · Tracking SSE · Support · /docs (Scalar)"]
        Hook["Webhook Verifier (Raw Bytes + 300s Replay Guard)"]
        Hub["TrackingHub (DashMap + broadcast fan-out)"]
        MW --> Auth --> Routes
        MW --> Hook
        Routes --> Hub
    end

    subgraph Workers["Supervised Tokio Background Workers"]
        direction LR
        WDisp["Dispatch Worker (XREADGROUP COUNT 4 + Batch Dedup)"]
        WTime["Timeout Sweeper (500ms)"]
        WOff["Offline Sweeper (5s / 60s TTL)"]
        WRec["Reconciler (5s / SKIP LOCKED)"]
        WPub["Single PSUBSCRIBE (order:track:*)"]
        WMet["Metrics Sampler (sysinfo 5s)"]
    end

    subgraph Data["Data Stores & AI"]
        direction LR
        PG["PostgreSQL 19 (Lock: offers → orders → riders · Partial Unique Indexes · CTEs)"]
        RD["Redis 8.6 (GEO + Heartbeat Pipeline · Streams · ZSET · Rate Limit · PubSub)"]
        AI["Meta Muse Ember 1.1 (Tool-Calling + Deterministic Delay Classifier)"]
    end

    Obs["Prometheus /metrics + OTel OTLP"]

    Cust --> MW
    Rest --> MW
    Rider --> MW
    Pay -->|"POST /api/payments/webhook"| MW

    Routes -->|"Idempotent Writes & ACID Tx"| PG
    Hook -->|"Atomic Dedupe + CTE Update"| PG
    Routes -->|"GEO Pipeline / Offer Queries"| RD
    Routes -->|"Read-Only Tools"| AI

    Routes -.->|"XADD dispatch:stream"| WDisp
    WDisp -->|"CREATE PENDING Offer"| PG
    WDisp -->|"ZADD Timeout"| RD
    WTime -->|"Expire + Re-enqueue"| PG
    WTime --> RD
    WOff -->|"Evict Stale Riders"| RD
    WRec -->|"Reconcile READY Orders"| PG
    WPub -->|"order:track:*"| Hub
    WPub --- RD
    WMet --> Obs
    MW --> Obs
```

---

## <img src="./assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> Core Capabilities

- **Zero Double Assignment & Capacity Safety** — Canonical lock ordering (`dispatch_offers` → `orders` → `riders`), `FOR UPDATE` expiry checks on the database clock, and PostgreSQL partial unique indexes (`uniq_accepted_offer_per_order`, `uniq_pending_offer_per_order`).
- **PostgreSQL 19 Idempotency** — Atomic `INSERT ... ON CONFLICT ... DO SELECT FOR UPDATE` idempotency keys for `POST /api/orders` with SHA-256 request body hashing.
- **High-Frequency Geospatial Dispatch** — Rider GPS pings write only to Redis (`GEOADD` + `ZADD` + `HSET` in a single pipeline) and never touch Postgres. Two-layer 60-second offline detection filters stale riders instantly at dispatch time and sweeps them every 5 seconds.
- **Async Dispatch & Resilience** — Redis Streams (`XREADGROUP`) dispatch consumer with progressive radius expansion (`3 → 6 → 12 → 25 km`), 30-second offer timeout cascades, route-aware batching (up to 2 orders/rider), and surge-aware prioritization.
- **Multiplexed Live Tracking (SSE)** — Hundreds of SSE subscribers share a single Redis `PSUBSCRIBE order:track:*` connection fanned out through an in-memory `DashMap<Uuid, broadcast::Sender<_>>`, emitting phase-aware rolling ETAs.
- **Signed Payment Webhooks** — Verifies HMAC-SHA256 over raw request bytes with constant-time comparison, 300-second replay window checks, and idempotent event deduplication.
- **Grounded AI Support (`muse-ember-1.1`)** — Read-only tool-calling agent powered by **Meta Muse Ember 1.1** (`muse-ember-1.1`) paired with a deterministic ops delay classifier (`ON_TIME`, `PAYMENT_PENDING`, `NO_RIDER_AVAILABLE`, `RIDER_OFFLINE`, etc.) and deterministic fallback so answers never hallucinate.
- **Dev-Friendly Logs, Metrics & OpenTelemetry** — Colored multi-line `pretty` logs in development (`tracing-subscriber` + ANSI), compact or structured JSON logs in production, automatic HTTP latency/counter/in-flight middleware, live process CPU & memory snapshots via `sysinfo`, Prometheus exposition at `GET /metrics`, and optional OpenTelemetry OTLP traces & metrics export (`--features otel`).

---

## <img src="./assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> Tech Stack

| Layer | Technology |
|---|---|
| **HTTP / SSE / OpenAPI** | Rust (Nightly, Edition 2024), Axum 0.8, Tower-HTTP, `utoipa` + Scalar (`/docs`) |
| **Primary Store** | PostgreSQL 19 (`postgres:19-alpine`) + `sqlx` |
| **Geo / Streams / PubSub / Rate Limit** | Redis 8.6 (`redis:8.6-alpine`) + Lua scripts |
| **AI Support** | **Meta Muse Ember 1.1** (`muse-ember-1.1`) with deterministic fallback |
| **Observability** | `tracing` (colored dev / JSON prod), `sysinfo` CPU/RAM, Prometheus `/metrics`, OpenTelemetry OTLP (`0.33.1`) |
| **Testing & Load** | `cargo-nextest`, `axum-test`, `rstest`, Testcontainers (`postgres:19-alpine`, `redis:8.6-alpine`), custom Rust simulator |
| **Dev Tooling & Builds** | Nix flake + `direnv`, `just`, `bacon`, `wild`/`mold`, `sccache`, `cargo-deny`, `taplo`, `cargo-forge`, `cargo-chef` |
| **CI/CD & Registry** | GitHub Actions (parallel cached PR checks) + GHCR (`ghcr.io/parazeeknova/tomato`) |

---

## <img src="./assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> Quick Start

### <img src="./assets/tomato_icon.svg" width="13" height="13" align="absmiddle" alt=""> 1. Clone & Install Cached Git Hooks
```bash
git clone https://github.com/parazeeknova/tomato.git
cd tomato
./scripts/install_hooks.sh   # or: just setup_hooks
```
Hooks validate `snake_case` filenames, enforce `<type>[<SCOPE>]: <summary>` commit headers, run content-cached `rustfmt` / `clippy` / unit tests, and auto-bump the repo version (`0.0.1` → … → `0.0.9` → `0.1.0` → … → `1.0.0`).

### <img src="./assets/tomato_icon.svg" width="13" height="13" align="absmiddle" alt=""> 2. Enter Dev Environment (Optional Nix + direnv)
```bash
direnv allow      # loads flake.nix nightly toolchain, wild/mold, sccache, and layered dev defaults
```

### <img src="./assets/tomato_icon.svg" width="13" height="13" align="absmiddle" alt=""> 3. Run
```bash
# Recommended: auto-starts PostgreSQL 19 + Redis 8.6 if not already running,
# runs embedded SQLx migrations on startup, and launches the API with colored dev logs + metrics snapshots
just run        # alias: just dev

# Or run the full stack in containers (PostgreSQL 19 + Redis 8.6 + API)
just dev_stack
```
Standalone helpers remain available if you want manual control: `just dev_up`, `just dev_down`, `just dev_logs`, and `just migrate`.

Once running:
- **Live Deployment:** [`https://tomatoapi.przknv.cc`](https://tomatoapi.przknv.cc) — [Dashboard (`/` )](https://tomatoapi.przknv.cc/) · [OpenAPI (`/docs`)](https://tomatoapi.przknv.cc/docs) · [`/openapi.json`](https://tomatoapi.przknv.cc/openapi.json) · [Health (`/health`)](https://tomatoapi.przknv.cc/health) · [Metrics (`/metrics`)](https://tomatoapi.przknv.cc/metrics)
- **Local defaults:** same paths on `http://localhost:8080` when running via `just run`.

---

## <img src="./assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> API Overview

All errors use a single envelope:
```json
{
  "error": {
    "code": "INVALID_STATE_TRANSITION",
    "message": "Cannot transition order from DELIVERED to CANCELLED",
    "details": {}
  }
}
```

| Method & Path | Role / Auth | Purpose |
|---|---|---|
| `GET /` | Public | Lightweight Askama + htmx 2 live dashboard (traffic, latency vs README, logs) |
| `GET /health` | Public | Liveness & service metadata |
| `GET /metrics` | Public | Prometheus runtime & HTTP metrics |
| `GET /docs` | Public | Scalar interactive OpenAPI UI |
| `POST /api/orders` | `customer`, `admin` | Idempotent order creation (`Idempotency-Key`) |
| `GET /api/orders/{id}` | Owner / Assigned / `admin` | Order details, status, and timestamps |
| `POST /api/orders/{id}/status` | `restaurant`, `rider`, `admin` | Guarded state transitions |
| `GET /api/orders/{id}/track` | Owner / Assigned / `admin` | Live SSE stream (`tracking_update` + rolling ETA) |
| `POST /api/riders/{id}/location` | `rider` (self), `admin` | High-frequency GPS ping (Redis pipeline only) |
| `GET /api/riders/{id}/offers` | `rider` (self), `admin` | Active non-expired dispatch offers |
| `POST /api/riders/{id}/offers/{offer_id}/accept` | `rider` (self), `admin` | Lock-ordered atomic offer acceptance |
| `POST /api/payments/webhook` | HMAC (`X-Signature`) | Raw-body verified & deduplicated payment webhook |
| `POST /api/support/ask` | Owner / Assigned / `admin` | Grounded Meta Muse Ember 1.1 tool-calling Q&A + `delay_reason` |
| `GET /api/dispatch/surge` | Public | Live demand/supply ratio & surge state |
| `POST /api/eval/actors` | Eval hook (`ENABLE_EVAL_HOOKS`) | Seeds actors + JWTs near `{lat, lng}` |

### <img src="./assets/tomato_icon.svg" width="13" height="13" align="absmiddle" alt=""> Automated Test Hooks & SSE Contract

- **`POST /api/eval/actors`** (404 unless `ENABLE_EVAL_HOOKS=true`): accepts `{"riders", "restaurants", "customers", "near": {"lat", "lng"}, "rider_capacity"}` and returns `{"riders": [{"id", "token", "capacity"}], "restaurants": [{"id", "token"}], "customers": [{"id", "token"}]}` with riders seeded online in Redis GEO + heartbeat.
- **`GET /api/riders/{id}/offers`**: returns `{"offers": [{"offer_id", "order_id"}]}` (strictly `PENDING` and unexpired).
- **`POST /api/payments/webhook`**: verifies `X-Signature: t=<unix_sec>,v1=<hex HMAC-SHA256(secret, "<t>.<raw body>")>` over raw bytes with ±300s replay window (default secret `whsec_aiopen_r2_test`).
- **`GET /api/orders/{id}/track` (SSE)**: accepts `Authorization: Bearer <jwt>` or `?token=<jwt>`, streams `event: tracking_update` JSON frames (`event_type`, `order_id`, `status`, `payment_status`, `rider_id`, `rider_location`, `speed_kmh`, `eta_seconds`, `timestamp`) with an immediate snapshot and 15s keep-alive comments.

---

## <img src="./assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> Verification & Load Testing

```bash
# Format, strict Clippy (--all-features), unit + Testcontainers integration tests
just check

# Unit tests only / integration tests only
just test_unit
just test_integration

# Supply-chain check
just deny

# 100-rider / 300-order concurrency simulator (use --orders 200 for the 200-order smoke run)
just sim --base-url https://tomatoapi.przknv.cc --riders 100 --orders 300 --duration-secs 120

# k6-style Rust HTTP ramp load benchmark (VUs, percentiles, SLA exit code)
cargo run --release --bin load_bench -- --base-url https://tomatoapi.przknv.cc --vus 100 --duration-secs 20 --ramp-secs 5 --p95-ms 800 --max-error-rate 0.01
```

---

## <img src="./assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> Benchmarks

Measured on `--release` binaries (`tomato_server` `10M` with **`mimalloc`**, `simulate` `5.5M`, `load_bench` `5.4M`) against `postgres:19-alpine` and `redis:8.6-alpine` on a `4`-vCPU host across **20 waves × 500 orders** (`150` riders/wave, **`10,000` orders total**, **`255,750` HTTP requests**, `drop_rate=0.05`, `offer_timeout_ms=1500`) plus an isolated **100-VU `load_bench`** ramp run.

<p align="center">
  <img src="./assets/tomato_bench_runs.svg" alt="Tomato Live 10K Load Test — 10,000/10,000 Orders Delivered, 255.8k HTTP Requests, 0 5xx Errors" width="640">
</p>

<p align="center">
  <img src="./assets/tomato_bench_latency.svg" alt="Tomato Live 10K Endpoint Latency — p50 and p90 Log-Scale Profile" width="640">
</p>

<p align="center">
  <img src="./assets/tomato_bench_resources.svg" alt="Tomato Live 10K CPU and Memory Utilization — Peak 76% of 1 Core, 82 MB RSS (mimalloc), 7.19 MB Redis Peak" width="640">
</p>

### <img src="./assets/tomato_icon.svg" width="13" height="13" align="absmiddle" alt=""> `load_bench` (k6-Style Rust Ramp Test)

<p align="center">
  <img src="./assets/tomato_table_load_bench.svg" alt="Tomato Live load_bench 3D Summary — 100 VUs, 373 req/s, 4.58 ms avg, 11.34 ms p95, 0 errors" width="640">
</p>

### <img src="./assets/tomato_icon.svg" width="13" height="13" align="absmiddle" alt=""> 10K Endpoint Latency Matrix (Bucket-Interpolated)

<p align="center">
  <img src="./assets/tomato_table_endpoints.svg" alt="Tomato Live 10K Endpoint Latency 3D Matrix — 255,750 requests, 0 HTTP 5xx" width="640">
</p>

### <img src="./assets/tomato_icon.svg" width="13" height="13" align="absmiddle" alt=""> ACID Invariants & Resource Footprint (`10,000` Orders)

<p align="center">
  <img src="./assets/tomato_table_invariants.svg" alt="Tomato Live ACID Invariants and Resource Footprint 3D Matrix — 10,000/10,000 delivered, 0 violations, 81.7 MB peak VmRSS" width="640">
</p>

<sub>HTTP status totals across `255,750` requests: `245,579` `200`, `10,000` `201`, `103` `409` (legitimate expired/incompatible-offer rejections), `68` `429` (`0.027%` rate-limit hits), and **`0` `5xx`**. Fixed Prometheus buckets keep each histogram series at a constant size; `/metrics` grows with the number of distinct `method`/`path`/`status` label sets. Swapping the global allocator to `mimalloc` cut peak `VmRSS` by **90.1%** (`825.2 MB` → `81.7 MB`).</sub>

---

## <img src="./assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> Branching, CI & Container Publishing

- **Workflow:** Develop on `dev` → open a Pull Request to `main` (direct pushes to `main` restricted by branch protection).
- **PR / `dev` CI ([`ci.yml`](./workflows/ci.yml)):** Runs 5 cached, parallel, non-overlapping jobs:
  1. `static_checks` — `rustfmt --check`, `taplo fmt --check`, and PR commit format validation
  2. `clippy` — `cargo clippy --workspace --all-targets --all-features -- -D warnings`
  3. `test_unit` — `cargo nextest run --workspace --profile unit`
  4. `test_integration` — Testcontainers (`postgres:19-alpine` + `redis:8.6-alpine`)
  5. `security` — `cargo-deny` advisories, licenses, bans, and sources
- **Release Image & Auto-Deploy ([`publish_image.yml`](./workflows/publish_image.yml)):** On push or PR merge to `main`, builds with `docker/build-push-action` + GHA Buildx cache, publishes to **`ghcr.io/parazeeknova/tomato`** (`v<VERSION>`, `sha-<commit>`, `latest`), triggers a Dokploy deployment via `DOKPLOY_URL` / `DOKPLOY_API_KEY` / `DOKPLOY_APPLICATION_ID`, and verifies `GET /health` on the live URL.

---

## <img src="./assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> Documentation

| Document | Purpose |
|---|---|
| **[Architecture](../docs/architecture.md)** | Storage split, lock ordering, PG19 idempotency, Redis Streams dispatch, SSE multiplexing, ETA math, and bonus subsystems |
| **[Engineering Rules (`AGENTS.md`)](../AGENTS.md)** | Strict Rust/Clippy rules, naming conventions, commit format, cached hooks, observability, and CI standards |
| **[License](../LICENSE)** | MIT License |

<p align="center">
  <img src="./assets/tomato_footer.svg" alt="Tomato Live" width="100%">
</p>
