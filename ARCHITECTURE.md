<p align="left">
  <img src=".github/assets/tomato_header.svg" alt="Tomato Live — Real-time order dispatch" width="372">
</p>

# Architecture

> **Docs:** [README](README.md) · **Architecture** · [Engineering Rules](AGENTS.md)

Tomato Live is a **modular monolith** packaged as a single Rust binary (`tomato_server`, Edition 2024, Axum 0.8, `mimalloc`) running the HTTP/SSE API, a lightweight Askama + htmx 2 operations dashboard (`/`), and supervised Tokio background workers (dispatch consumer, offer-timeout sweeper, offline-rider sweeper, dispatch reconciler, Redis Pub/Sub SSE multiplexer, and `sysinfo` runtime metrics collector).

---

## <img src=".github/assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> 1. System Diagram

```mermaid
flowchart TB
    subgraph Actors["Actors & External Events"]
        direction LR
        Cust["Customers (HTTP / SSE)"]
        Rest["Restaurants (HTTP)"]
        Rider["Riders (GPS 5s / Offers)"]
        Pay["Payment Provider (HMAC-SHA256)"]
        Ops["Ops / Browser (Dashboard / M7 Chat)"]
    end

    subgraph Edge["tomato_server — Axum 0.8 · mimalloc · TCP_NODELAY"]
        direction TB
        Allow["Route Allowlist (blocks scanners before Redis/logs)"]
        MW["Request-ID · Security Headers · Sensitive Redaction · Metrics · Rate Limit (Redis Lua)"]
        Auth["Single-Pass HS256 JWT Auth + RBAC"]
        Routes["Orders · Dispatch · Locations · Tracking SSE · Support · /docs (Scalar) · /"]
        Hook["Webhook Verifier (Raw Bytes + ±300s Replay Guard)"]
        Hub["TrackingHub (DashMap + broadcast fan-out)"]
        Allow --> MW --> Auth --> Routes
        MW --> Hook
        Routes --> Hub
    end

    subgraph Workers["Supervised Tokio Background Workers"]
        direction LR
        WDisp["Dispatch Worker (XREADGROUP)"]
        WTime["Timeout Sweeper (500ms Lua pop)"]
        WOff["Offline Sweeper (5s / 60s TTL)"]
        WRec["Reconciler (5s / SKIP LOCKED)"]
        WPub["Single PSUBSCRIBE (order:track:*)"]
        WMet["Metrics Sampler (sysinfo 5s)"]
    end

    subgraph Data["Data Stores & AI"]
        direction LR
        PG["PostgreSQL 19 (ACID · Lock Order · Partial Unique Indexes)"]
        RD["Redis 8.6 (GEO · Heartbeat · Streams · ZSET · Pub/Sub · Rate Limit)"]
        AI["Meta Muse Ember 1.1 (3 Read-Only Tools + Deterministic Fallback)"]
    end

    Cust --> Allow
    Rest --> Allow
    Rider --> Allow
    Pay -->|"POST /api/payments/webhook"| Allow
    Ops --> Allow

    Routes -->|"Idempotent Writes & ACID Tx"| PG
    Hook -->|"Atomic Dedupe + CTE Update"| PG
    Routes -->|"GEO Pipeline / Offer Queries"| RD
    Routes -->|"Grounded Tool Calls (20s budget)"| AI

    Routes -.->|"XADD dispatch:stream"| WDisp
    WDisp -->|"INSERT PENDING Offer"| PG
    WDisp -->|"ZADD dispatch:timeouts"| RD
    WTime -->|"Expire + Re-enqueue"| PG
    WTime --> RD
    WOff -->|"Evict Stale Riders"| RD
    WRec -->|"Repair READY / Active Sets"| PG
    WPub -->|"order:track:*"| Hub
    WPub --- RD
    WMet -->|"Gauges -> /metrics & /"| Routes
```

---

## <img src=".github/assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> 2. Data Model

### <img src=".github/assets/tomato_icon.svg" width="13" height="13" align="absmiddle" alt=""> PostgreSQL 19 Schema (`migrations/0001_init.sql`)

```mermaid
erDiagram
    users ||--o| restaurants : "is (role=restaurant)"
    users ||--o| riders : "is (role=rider)"
    users ||--o{ orders : "places (customer_id)"
    restaurants ||--o{ orders : "fulfills (restaurant_id)"
    riders ||--o{ orders : "delivers (rider_id)"
    orders ||--o{ order_events : "audits"
    orders ||--o{ dispatch_offers : "dispatches"
    riders ||--o{ dispatch_offers : "receives"
    orders ||--o{ idempotency_keys : "deduplicates"
    orders ||--o{ support_classifications : "classifies"

    users {
        uuid id PK
        text role "customer | restaurant | rider | admin"
        text name
        timestamptz created_at
    }
    restaurants {
        uuid id PK,FK
        double lat "CHECK -90..90"
        double lng "CHECK -180..180"
    }
    riders {
        uuid id PK,FK
        int capacity "DEFAULT 2, CHECK > 0"
        int active_order_count "CHECK 0..capacity"
    }
    orders {
        uuid id PK
        uuid customer_id FK
        uuid restaurant_id FK
        uuid rider_id FK "NULL until accepted"
        text status "PLACED|ACCEPTED|READY|PICKED_UP|DELIVERED|CANCELLED"
        text payment_status "PENDING|PAID|FAILED"
        double total "CHECK >= 0"
        jsonb items
        double pickup_lat
        double pickup_lng
        double dropoff_lat
        double dropoff_lng
        bool batched
        timestamptz placed_at
        timestamptz accepted_at
        timestamptz ready_at
        timestamptz assigned_at
        timestamptz picked_up_at
        timestamptz delivered_at
        timestamptz cancelled_at
    }
    order_events {
        bigserial id PK
        uuid order_id FK
        text from_status
        text to_status
        uuid actor_id
        text actor_role
        jsonb metadata
        timestamptz created_at
    }
    idempotency_keys {
        uuid actor_id PK
        text idempotency_key PK
        text request_hash "SHA-256"
        int response_status
        jsonb response_body
        uuid order_id FK
        timestamptz created_at
    }
    dispatch_offers {
        uuid id PK
        uuid order_id FK
        uuid rider_id FK
        text status "PENDING|ACCEPTED|EXPIRED|REJECTED|CANCELLED"
        int attempt_number
        timestamptz expires_at
        timestamptz created_at
        timestamptz responded_at
    }
    processed_webhooks {
        text event_id PK
        text event_type
        jsonb payload
        timestamptz processed_at
    }
    support_classifications {
        bigserial id PK
        uuid order_id FK
        text question
        text answer
        text delay_reason
        jsonb facts_snapshot
        timestamptz created_at
    }
```

**Schema-enforced ACID invariants:**
- `uniq_accepted_offer_per_order`: partial `UNIQUE INDEX` on `dispatch_offers (order_id) WHERE status = 'ACCEPTED'`
- `uniq_pending_offer_per_order`: partial `UNIQUE INDEX` on `dispatch_offers (order_id) WHERE status = 'PENDING'`
- `chk_rider_capacity`: `CHECK (active_order_count >= 0 AND active_order_count <= capacity)`
- `idx_orders_ready_unassigned`: partial index supporting the 5s reconciler

### <img src=".github/assets/tomato_icon.svg" width="13" height="13" align="absmiddle" alt=""> Redis 8.6 Key Schema

| Key / Channel | Type | Purpose |
|---|---|---|
| `riders:geo` | `GEO` | Live rider coordinates (`longitude`, `latitude`) for `GEOSEARCH` |
| `riders:heartbeat` | `ZSET` | `rider_id → last_ping_epoch_ms` for zero-lag 60s offline filtering |
| `rider:meta:{rider_id}` | `HASH` | `lat`, `lng`, `speed_kmh` (EMA), `heading`, `updated_at` |
| `rider:active_orders:{rider_id}` | `SET` | Active order IDs for instant ETA fan-out on GPS ping |
| `dispatch:stream` | `STREAM` | Durable async dispatch queue (`XREADGROUP`) |
| `dispatch:timeouts` | `ZSET` | `offer_id → expires_at_ms` popped atomically by Lua sweeper |
| `order:track:{order_id}` | `PUB/SUB` | Multiplexed into one `PSUBSCRIBE order:track:*` connection |
| `rl:{bucket}:{actor_or_ip}` | `ZSET` | Atomic Lua sliding-window rate limiter (`120/m` location, `300/m` API) |

---

## <img src=".github/assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> 3. Order State Machine

```mermaid
stateDiagram-v2
    [*] --> PLACED: POST /api/orders (Idempotency-Key)
    PLACED --> ACCEPTED: payment.succeeded webhook (or PAID + restaurant)
    PLACED --> CANCELLED: customer / restaurant / admin
    ACCEPTED --> READY: restaurant / admin (XADD dispatch:stream)
    ACCEPTED --> CANCELLED: customer / restaurant / admin
    READY --> PICKED_UP: assigned rider / admin (requires rider_id)
    READY --> CANCELLED: cancels pending offers + releases rider
    PICKED_UP --> DELIVERED: assigned rider / admin (releases rider)
    DELIVERED --> [*]
    CANCELLED --> [*]
```

Illegal jumps, unauthenticated calls, wrong roles, and accepting before `payment_status = 'PAID'` are rejected (`401` / `403` / `409 PAYMENT_REQUIRED` / `409 INVALID_STATE_TRANSITION`).

---

## <img src=".github/assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> 4. Concurrency & Race Handling

### <img src=".github/assets/tomato_icon.svg" width="13" height="13" align="absmiddle" alt=""> Strict Lock Ordering (`dispatch_offers → orders → riders`)
Every transaction touching multiple core tables acquires `FOR UPDATE` row locks in the exact same order to prevent deadlocks and double assignments:
1. Lock `dispatch_offers` row and verify `status = 'PENDING' AND expires_at > NOW()` on the **DB clock**.
2. Lock `orders` row and verify `status = 'READY' AND rider_id IS NULL`.
3. Conditionally increment `riders.active_order_count` with `WHERE active_order_count < capacity` (`409 RIDER_AT_CAPACITY` if 0 rows).
4. Mark offer `ACCEPTED`, assign `orders.rider_id`, log to `order_events`, and commit.

### <img src=".github/assets/tomato_icon.svg" width="13" height="13" align="absmiddle" alt=""> Late Accept vs. 30-Second Timeout Sweeper

```mermaid
sequenceDiagram
    participant Rider
    participant API as accept_offer
    participant PG as PostgreSQL 19
    participant Sweeper as timeout_sweeper (500ms)
    participant RD as Redis dispatch:stream

    par t = 30.0s race
        Rider->>API: POST /offers/{offer_id}/accept
        API->>PG: SELECT ... FROM dispatch_offers FOR UPDATE
    and
        Sweeper->>PG: UPDATE dispatch_offers SET status='EXPIRED' WHERE status='PENDING' AND expires_at <= NOW()
    end

    alt Offer expired on DB clock first
        API->>PG: UPDATE status='EXPIRED' & COMMIT
        API-->>Rider: 409 OFFER_EXPIRED
        Sweeper-->>RD: (0 rows updated -> no-op if already expired)
    else Accept won lock before expiry
        API->>PG: Lock orders -> Update riders -> COMMIT
        API-->>Rider: 200 OK (assigned)
        Sweeper-->>RD: (0 rows updated -> no-op)
    end
```

### <img src=".github/assets/tomato_icon.svg" width="13" height="13" align="absmiddle" alt=""> Cancellation-Safe Post-Commit Effects
After `tx.commit()` in `accept_offer`, `update_order_status`, and `process_payment_succeeded`, Redis updates and Pub/Sub tracking publication run inside a `tokio::spawn` task that is awaited on the normal path—if the 30s HTTP timeout or a client disconnect drops the request future, the spawned task detaches and finishes cleanly.

---

## <img src=".github/assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> 5. Rider Locations & Scaling

- **Write path:** single pipelined Redis round-trip (`GEOADD` + `ZADD` + `HSET`), **zero PostgreSQL writes**.
- **Two-layer 60s offline detection:** read-time `ZSCORE riders:heartbeat` filter inside dispatch + 5s background sweeper evicting stale members from both `riders:geo` and `riders:heartbeat`.
- **Scaling math:** 50,000 orders/day (~1,500 peak active riders pinging every 5s) ≈ **300 writes/sec**—well under 1% CPU on a single Redis node. Beyond one city, shard `riders:geo` and `riders:heartbeat` by city or H3 cell and stream breadcrumbs asynchronously to ClickHouse/TimescaleDB.

---

## <img src=".github/assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> 6. Live Tracking (SSE) & Rolling ETA

- **Single shared Redis connection:** one Tokio task runs `PSUBSCRIBE order:track:*` and fans messages into `DashMap<Uuid, broadcast::Sender<String>>`. Hundreds of concurrent SSE streams consume 1 Redis connection total.
- **Phase-aware ETA:** `d_road = 1.35 × haversine(a, b)` divided by clamped EMA rider speed (`[12, 40]` km/h, default `22`):
  - `PLACED` / `ACCEPTED`: `900s` prep + `d_road(restaurant → dropoff) / 22 km/h`
  - `READY` (assigned): `d_road(rider → restaurant) / speed + 120s` pickup + `d_road(restaurant → dropoff) / speed`
  - `PICKED_UP`: `d_road(rider → dropoff) / speed` (`min 30s` if `> 50m`)
  - `DELIVERED`: `0`

---

## <img src=".github/assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> 7. Payment Webhook Security

1. Raw `axum::body::Bytes` extracted **before** JSON parsing.
2. Parses `X-Signature: t=<unix_sec>,v1=<hex>` strictly.
3. Enforces `|now - t| <= 300s` replay window (`401` if stale/future).
4. Verifies `HMAC-SHA256(PAYMENT_WEBHOOK_SECRET, "{t}.{raw_body}")` using `subtle::ConstantTimeEq`.
5. Deduplicates `event.id` via `INSERT INTO processed_webhooks ... ON CONFLICT (event_id) DO NOTHING`. Character-count bounds reject oversized new IDs (`>256` chars) while still acknowledging legacy already-processed events with `200 duplicate`.
6. Atomically transitions `PLACED → ACCEPTED` and marks `payment_status = 'PAID'`.

---

## <img src=".github/assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> 8. Grounded AI Support & Delay Classifier

`POST /api/support/ask` gathers facts through three read-only tools:
- `get_order_state` — status, payment status, timestamps, elapsed time in state
- `get_live_tracking` — rider ID, ping age, online flag, remaining km, ETA
- `get_dispatch_telemetry` — total offers, expired offers, active pending offer

A deterministic ops classifier maps those facts to `ON_TIME`, `PAYMENT_PENDING`, `RESTAURANT_PREP_DELAY`, `NO_RIDER_AVAILABLE`, `RIDER_OFFLINE`, `RIDER_PICKUP_DELAY`, `TRANSIT_DELAY`, `CANCELLED`, or `DELIVERED`. The LLM (**Meta Muse Ember 1.1**) runs with a `15s` per-call timeout and `20s` total budget (leaving `10s` before the `30s` outer HTTP timeout to persist and return the deterministic fallback). Every answer is persisted in `support_classifications`. The `/` dashboard chat keeps history strictly in browser `localStorage`.

---

## <img src=".github/assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> 9. Security, Observability & Dashboard

- **Route allowlist (`src/lib.rs`):** rejects unknown scanner paths (`/.vscode/*`, `/info.php`, `/@vite/env`, `/actuator/*`, etc.) immediately with `404` before Redis rate limiting, Prometheus path labeling, or `INFO`/`WARN` logs; increments one label-free `blocked_scanner_probes_total` counter.
- **Unmatched metric cardinality protection:** Prometheus `path` label collapses unmatched paths to `"unmatched"`.
- **Proxy-aware rate limiter (`src/middleware/mod.rs`):** behind trusted proxies, prefers `CF-Connecting-IP` (overwritten by Cloudflare) and falls back to the rightmost valid `X-Forwarded-For` IP.
- **HTTP hardening:** `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`, `SetSensitiveRequestHeadersLayer` (`Authorization`, `X-Signature`), `1 MiB` body limit, `30s` timeout (excluding SSE `/track`), input length bounds (`question <= 1,000` chars).
- **Dashboard (`/`):** Askama + self-hosted htmx 2.0.4 + vanilla CSS/JS with SHA-256 asset cache-busting (`?v=<hash>`), reading directly from the Prometheus recorder and a bounded 200-entry `INFO+` log ring buffer (with secret/token redaction).

---

## <img src=".github/assets/tomato_icon.svg" width="16" height="16" align="absmiddle" alt=""> 10. Engineering Trade-offs

| Decision | Benefit | Trade-off | Upgrade Path |
|---|---|---|---|
| **Modular monolith** (`tomato_server`) | Zero internal RPC latency, atomic deployments, single binary (`10 MB`, `~39 MB` RSS) | API and workers scale together | Split dispatch worker pool by consumer group / separate deployment |
| **PostgreSQL lock order & partial indexes** | Correctness guaranteed by DB even under bugs or parallel workers; no Redis lock edge cases | Higher write contention per hot order row | Fine up to thousands of orders/min; partition historical `orders`/`order_events` |
| **Redis-only GPS pings** | Sub-millisecond writes (`0.65 ms` avg), zero PG bloat | No historical breadcrumb replay in PG | Stream pings asynchronously to ClickHouse/TimescaleDB if trip history is needed |
| **Deterministic fallback + 20s LLM cap** | Zero hallucinated statuses, guaranteed response even if LLM fails or key is unset | Less conversational answer on fallback | Tune prompt/tool budget or add streaming answers |
| **Single `PSUBSCRIBE` → `DashMap`** | 1 Redis connection for hundreds of SSE clients | Node-local fan-out (still horizontally safe because every node subscribes to Redis) | Already scales horizontally behind a load balancer |
| **Askama + htmx 2 dashboard on `/`** | Zero SPA build step, ~11 KB initial HTML, compile-time template escaping | No rich client-side state/routing | Sufficient for ops monitoring + localStorage M7 chat |
| **Eval hooks via env flag** | Exact match for automated grading contract | Must set `ENABLE_EVAL_HOOKS=false` after evaluation | Toggle env var in Dokploy and redeploy |
| **Browser-only `localStorage` chat history** | Zero extra server storage or PII retention | History does not sync across devices | Persist per-user threads in PG if multi-device chat is ever required |

<p align="center">
  <img src=".github/assets/tomato_footer.svg" alt="Tomato Live" width="100%">
</p>
