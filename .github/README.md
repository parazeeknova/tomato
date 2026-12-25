<p align="left">
  <img src="./assets/tomato_header.svg" alt="Tomato Live — Real-time order dispatch" width="372">
</p>

[![CI](https://img.shields.io/github/actions/workflow/status/parazeeknova/tomato/ci.yml?style=flat-square&label=ci&color=2d6a4f&labelColor=2b1d1e)](https://github.com/parazeeknova/tomato/actions/workflows/ci.yml)
[![Container](https://img.shields.io/badge/ghcr.io-tomato-e63946?style=flat-square&labelColor=2b1d1e)](https://github.com/parazeeknova/tomato/pkgs/container/tomato)
[![Rust](https://img.shields.io/badge/rust-nightly%20%7C%202024-b51d2a?style=flat-square&labelColor=2b1d1e)](../rust-toolchain.toml)
[![Postgres](https://img.shields.io/badge/postgres-19-e63946?style=flat-square&labelColor=2b1d1e)](../compose.yaml)
[![Redis](https://img.shields.io/badge/redis-8.6-c1121f?style=flat-square&labelColor=2b1d1e)](../compose.yaml)
[![AI](https://img.shields.io/badge/ai-muse--ember--1.1-52b788?style=flat-square&labelColor=2b1d1e)](../docs/context.md)
[![License: MIT](https://img.shields.io/badge/license-MIT-40916c?style=flat-square&labelColor=2b1d1e)](../LICENSE)

**Tomato Live** is a high-concurrency food-delivery order dispatch and live tracking backend written in **Rust** (Edition 2024, Axum 0.8). It is engineered for **50,000+ orders/day** in a single city with strict ACID dispatch guarantees—zero double assignments, hard rider capacity enforcement, sub-second geospatial matching, multiplexed real-time SSE tracking with rolling ETAs, signed payment webhooks, runtime observability (colored dev logs, CPU/RAM metrics, Prometheus `/metrics`, OpenTelemetry OTLP), and grounded AI customer support powered by **Meta Muse Ember 1.1** (`muse-ember-1.1`).

```mermaid
xychart-beta
    title "Evaluation Coverage Breakdown (100 Core + 30 Bonus = 130 pts)"
    x-axis ["API & Auth", "State/Idemp", "Locations", "Dispatch", "Tracking", "Payments", "AI Support", "Engineering", "Bonus"]
    y-axis "Points" 0 --> 32
    bar [10, 15, 10, 20, 15, 10, 10, 10, 30]
```

<p align="center">
  <img src="./assets/tomato_bench_avg.svg" alt="Tomato Live Average Performance Snapshot — 4.58ms load_bench avg, 475 req/s, 82 MB VmRSS (mimalloc), 31% avg CPU, 7.19 MB Redis peak" width="640">
</p>

---

## <img src="./assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> How It Works

```mermaid
flowchart LR
    Client["Customers / Restaurants / Riders"] -->|HTTP / SSE| API["tomato_server (Axum 0.8)"]
    Webhook["Payment Provider (HMAC)"] -->|POST /api/payments/webhook| API

    API -->|ACID locks & idempotency| PG["PostgreSQL 19"]
    API -->|GEO / Heartbeat / Streams / Rate Limit| Redis["Redis 8.6"]
    API -->|Tool-grounded Q&A| AI["Meta Muse Ember 1.1"]

    subgraph Workers["Supervised Tokio Workers"]
        Dispatch["Dispatch Consumer (XREADGROUP)"]
        Timeouts["Timeout Sweeper (500ms)"]
        Offline["Offline Sweeper (5s)"]
        Reconciler["Reconciler (5s)"]
        PubSub["Single PSUBSCRIBE Multiplexer"]
        Metrics["Runtime Metrics (sysinfo)"]
    end

    API --- Workers
    Workers --> PG
    Workers --> Redis
    API -->|/metrics & OTLP| Obs["Prometheus / OTel Collector"]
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

### <img src="./assets/tomato_icon.svg" width="13" height="13" align="absmiddle" alt=""> 3. Run Locally or with Docker Compose
```bash
# Full stack (PostgreSQL 19 + Redis 8.6 + API)
just dev_stack

# Or start dependencies only and run with colored dev logs + metrics snapshots
just dev_up
just migrate
just run
```

Once running:
- **Health:** `http://localhost:8080/health`
- **Interactive OpenAPI Docs (Scalar):** `http://localhost:8080/docs`
- **OpenAPI JSON Spec:** `http://localhost:8080/openapi.json`
- **Prometheus Metrics:** `http://localhost:8080/metrics`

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

# 100-rider / 300-order concurrency simulator
just sim --base-url http://localhost:8080 --riders 100 --orders 300 --duration-secs 120

# k6-style Rust HTTP ramp load benchmark (VUs, percentiles, SLA exit code)
cargo run --release --bin load_bench -- --base-url http://localhost:8080 --vus 100 --duration-secs 20 --ramp-secs 5 --p95-ms 250 --max-error-rate 0.01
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

| VUs | Duration | Total / OK / 429 / Err | Throughput | Min | Avg | `p50` | `p90` | `p95` | `p99` | Max | SLA |
|---:|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---|
| `100` | `20.25s` | `7,557` / `7,170` / `387` / **`0`** | **`373 req/s`** | `0.48 ms` | **`4.58 ms`** | `2.36 ms` | `8.64 ms` | **`11.34 ms`** | `31.90 ms` | `300.32 ms` | **PASS** |

### <img src="./assets/tomato_icon.svg" width="13" height="13" align="absmiddle" alt=""> 10K Endpoint Latency Matrix (Bucket-Interpolated)

| Endpoint | `n` | Avg (ms) | `p50` (ms) | `p90` (ms) | `p99` (ms) | Status |
|---|---:|---:|---:|---:|---:|---|
| `GET /api/riders/{id}/offers` | `180,493` | `28.40` | `2.17` | `6.29` | `517.93` | `200` |
| `POST /api/riders/{id}/location` | `14,993` | `5.98` | `4.84` | `15.19` | `24.37` | `200` |
| `POST /api/riders/{id}/offers/{offer_id}/accept` | `10,103` | `38.56` | `21.27` | `48.99` | `229.26` | `200` / `409` *(103)* |
| `POST /api/orders/{id}/status` | `30,000` | `376.12` | `23.79` | `892.46` | `5,000.00` | `200` |
| `POST /api/orders` *(500-way burst)* | `10,000` | `382.13` | `324.22` | `848.36` | `2,177.42` | `201` |
| `POST /api/payments/webhook` *(500-way burst)* | `10,000` | `771.89` | `464.89` | `1,607.17` | `5,000.00` | `200` |
| `GET /api/dispatch/surge` | `20` | `4.11` | `3.57` | `9.00` | `22.00` | `200` |
| `POST /api/support/ask` | `20` | `19.75` | `17.50` | `50.00` | `95.00` | `200` |
| `GET /api/orders/{id}/track` (SSE init) | `100` | `311.96` | `229.31` | `485.29` | `2,200.00` | `200` |

### <img src="./assets/tomato_icon.svg" width="13" height="13" align="absmiddle" alt=""> ACID Invariants & Resource Footprint (`10,000` Orders)

| Check | Result | Resource / Runtime | Value |
|---|---|---|---:|
| `orders_total` / `delivered` | **`10,000` / `10,000`** | Total Wall / Avg Rate | `538.2s` / **`475 req/s`** |
| `double_accepted_offers` | **`0`** | CPU (`avg` / `peak`, 1 core = 100%) | **`30.7%` / `75.6%`** |
| `double_pending_offers` | **`0`** | `VmRSS` (`idle` → `peak` → `end`) | `21.7` → **`81.7`** → **`79.8 MB`** *(was 825 MB glibc)* |
| `capacity_violations` | **`0`** | Redis `used` / `peak` (`4` clients, `1` `PSUBSCRIBE`) | `6.70 MB` / **`7.19 MB`** |
| `active_order_count_sum == assigned_incomplete` | **`0 == 0`** | Open FDs (`idle` → `peak` → `end`) | `17` → **`817`** → **`45`** |
| `expired_offers` re-dispatched / `support_classifications` | `7,501` / `20` | `/metrics` size / `ERROR` / `SIGTERM` | `22.6 KB` / **`0`** / **`0`** |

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
- **Release Image ([`publish_image.yml`](./workflows/publish_image.yml)):** On merge to `main`, builds with `docker/build-push-action` + GHA Buildx cache and publishes to **`ghcr.io/parazeeknova/tomato`** tagged with `v<VERSION>`, `sha-<commit>`, and `latest`.

---

## <img src="./assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> Documentation

| Document | Purpose |
|---|---|
| **[Architecture](../docs/architecture.md)** | Storage split, lock ordering, PG19 idempotency, Redis Streams dispatch, SSE multiplexing, ETA math, and bonus subsystems |
| **[Master Specification](../docs/context.md)** | Full API contracts, database schema, milestone specs, and integration test matrix |
| **[Engineering Rules (`AGENTS.md`)](../AGENTS.md)** | Strict Rust/Clippy rules, naming conventions, commit format, cached hooks, observability, and CI standards |
| **[License](../LICENSE)** | MIT License |

<p align="center">
  <img src="./assets/tomato_footer.svg" alt="Tomato Live" width="100%">
</p>
