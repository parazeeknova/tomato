<p align="left">
  <img src="../.github/assets/tomato_header.svg" alt="Tomato Live — Real-time order dispatch" width="372">
</p>

# Architecture

> **Docs:** [README](../.github/README.md) · **Architecture** · [Master Spec](./context.md) · [Engineering Rules](../AGENTS.md)

Tomato Live is a **modular monolith** packaged as a single Rust binary (`tomato_server`) running an Axum HTTP/SSE server alongside supervised Tokio background workers (dispatch consumer, offer-timeout sweeper, offline-rider sweeper, dispatch reconciler, Redis Pub/Sub SSE multiplexer, and `sysinfo` runtime metrics collector).

## 1. Storage & Responsibility Split

| Store | Owns | Why |
|---|---|---|
| **PostgreSQL 19** | Users, restaurants, riders (`capacity`, `active_order_count`), orders, `order_events`, `dispatch_offers`, `idempotency_keys`, `processed_webhooks`, `support_classifications` | Strict ACID transactions, deterministic row locks, schema-enforced uniqueness and capacity invariants. |
| **Redis 8.6** | `riders:geo` (GEO), `riders:heartbeat` (ZSET), `rider:meta:{id}` (HASH), `rider:active_orders:{id}` (SET), `dispatch:stream` (Stream), `dispatch:timeouts` (ZSET), `order:track:{id}` (Pub/Sub), rate-limit sliding windows | Sub-millisecond writes for 5s GPS pings (never touches Postgres), geospatial radius queries, async dispatch queue, and fan-out. |

## 2. Concurrency & Correctness Invariants

### Preventing Double Assignment & Capacity Overflow
We never rely on Redis distributed locks for assignment correctness. Every invariant is enforced in PostgreSQL across two layers:

1. **Schema Constraints (Impossible to violate even on bugs):**
   - `UNIQUE INDEX uniq_accepted_offer_per_order ON dispatch_offers (order_id) WHERE status = 'ACCEPTED'`
   - `UNIQUE INDEX uniq_pending_offer_per_order ON dispatch_offers (order_id) WHERE status = 'PENDING'`
   - `CHECK (active_order_count >= 0 AND active_order_count <= capacity)` on `riders`

2. **Strict Lock-Ordered Acceptance Transaction (`POST /api/riders/:id/offers/:offerId/accept`):**
   Locks are always acquired in the canonical order **`dispatch_offers` → `orders` → `riders`** to eliminate deadlocks:
   1. `SELECT ... FROM dispatch_offers WHERE id = $1 AND rider_id = $2 FOR UPDATE`
      Verify `status = 'PENDING'` **and** `expires_at > NOW()` (using the DB clock).
   2. `SELECT ... FROM orders WHERE id = $order_id FOR UPDATE`
      Verify `status = 'READY'` and `rider_id IS NULL`.
   3. `UPDATE riders SET active_order_count = active_order_count + 1 WHERE id = $2 AND active_order_count < capacity RETURNING active_order_count`
      If 0 rows updated, rollback with `409 RIDER_AT_CAPACITY`.
   4. Mark offer `ACCEPTED`, set `orders.rider_id = $2` and `assigned_at = NOW()`, cancel any other pending offers for the order, log to `order_events`, and commit.

### Late Acceptance vs. 30-Second Timeout Race
At `t = 30.0s`, the timeout sweeper and a late `POST /accept` can race on the same offer:
- Both acquire `FOR UPDATE` on `dispatch_offers(id)`.
- Inside `accept`, we check `expires_at > NOW()` rather than trusting `status = 'PENDING'` alone. If expired, `accept` transitions the offer to `EXPIRED`, commits, and returns `409 OFFER_EXPIRED`.
- The sweeper executes `UPDATE dispatch_offers SET status = 'EXPIRED', responded_at = NOW() WHERE id = $1 AND status = 'PENDING' AND expires_at <= NOW() RETURNING order_id`. If 1 row returns, it re-enqueues `order_id` onto `dispatch:stream`. If 0 rows return (already accepted or already expired by a late accept), it is a no-op.

### PostgreSQL 19 Idempotency (`POST /api/orders` & Webhooks)
- `POST /api/orders` requires `Idempotency-Key` and hashes the canonical request body (`SHA-256`).
- Uses PostgreSQL 19's `INSERT INTO idempotency_keys ... ON CONFLICT (actor_id, idempotency_key) DO SELECT FOR UPDATE RETURNING ...` inside the creation transaction to atomically claim the key or lock-and-read an existing/in-flight result in one round-trip.
- Matching hash replays the exact stored response (`id`, `status`, `total`); mismatched hash returns `409 IDEMPOTENCY_CONFLICT`.

## 3. Order State Machine

Legal transitions enforced by a pure Rust transition validator + DB row lock:

| From | Allowed Next | Guard & Side Effects |
|---|---|---|
| `PLACED` | `ACCEPTED` | Requires `payment_status = 'PAID'` (normally triggered atomically by `payment.succeeded` webhook). |
| `PLACED` | `CANCELLED` | Customer, restaurant, or admin. |
| `ACCEPTED` | `READY` | Owning restaurant or admin. Commits, then publishes `order_id` to `dispatch:stream`. |
| `ACCEPTED` | `CANCELLED` | Customer, restaurant, or admin. |
| `READY` | `PICKED_UP` | Assigned rider or admin; requires `rider_id IS NOT NULL`. |
| `READY` | `CANCELLED` | Cancels pending offers; if `rider_id` assigned, decrements `riders.active_order_count` and removes from Redis `rider:active_orders:{rider_id}`. |
| `PICKED_UP` | `DELIVERED` | Assigned rider or admin. Decrements `riders.active_order_count` and clears Redis active order set. |
| `DELIVERED` / `CANCELLED` | *(terminal)* | All transitions rejected with `409 INVALID_STATE_TRANSITION`. |

## 4. Rider Locations & Scaling

### Write Path (`POST /api/riders/:id/location`)
Pings never touch PostgreSQL. Each ping executes a single pipelined Redis round-trip:
1. `GEOADD riders:geo <lng> <lat> <rider_id>`
2. `ZADD riders:heartbeat <now_ms> <rider_id>`
3. `HSET rider:meta:<rider_id> lat <lat> lng <lng> speed_kmh <ema_speed> heading <h> updated_at <now_ms>`

If `SMEMBERS rider:active_orders:<rider_id>` is non-empty, updated ETAs are computed in memory and published to `order:track:<order_id>`.

### 60-Second Offline Detection (Two-Layer)
1. **Read-time filter (zero lag):** Dispatch pipelines `ZSCORE riders:heartbeat` for `GEOSEARCH` candidates and drops any rider with `now_ms - score > RIDER_OFFLINE_MS`.
2. **Background sweeper (every 5s):** Removes stale IDs (`ZRANGEBYSCORE riders:heartbeat -inf (now_ms - 60000)`) from both `riders:geo` and `riders:heartbeat`.

### Scaling Path
At 50,000 orders/day (~1,500 peak active riders pinging every 5s = ~300 writes/sec), a single Redis node uses less than 1% CPU. Scaling beyond a single city shards `riders:geo` and `riders:heartbeat` by city/H3 cell, keeps SSE fan-out horizontally scalable via Redis Pub/Sub, and streams historical breadcrumbs asynchronously to ClickHouse/TimescaleDB if trip replay is needed.

## 5. Async Dispatch Engine

1. **Trigger:** Transition to `READY` commits to Postgres, then `XADD dispatch:stream * order_id <uuid>`. A 5-second **reconciliation sweeper** catches any `READY` order with `rider_id IS NULL` and no `PENDING` offer (covers crash between DB commit and `XADD`).
2. **Consumer (`XREADGROUP`):**
   - Loads order + previously offered rider IDs from `dispatch_offers`.
   - Runs `GEOSEARCH riders:geo FROMLONLAT <pickup_lng> <pickup_lat> BYRADIUS <r> km ASC COUNT 50` with progressive radius expansion (`3 → 6 → 12 → 25 km`).
   - Filters offline riders (`heartbeat > 60s`), already-offered riders, and riders at capacity in Postgres (`active_order_count < capacity`).
   - Inserts `dispatch_offers (status='PENDING', expires_at=NOW() + OFFER_TIMEOUT_MS)` and schedules `ZADD dispatch:timeouts <expires_at_ms> <offer_id>`.
   - If no rider is currently available, schedules a delayed retry in 3 seconds (resetting the exclusion set after a full sweep).
3. **Timeout Sweeper (500ms tick):** Atomically pops due `offer_id`s from `dispatch:timeouts` via Lua, runs the conditional Postgres expiry `UPDATE`, and re-adds expired orders to `dispatch:stream`.

## 6. Live Tracking & ETA

- **Connection Multiplexing:** One background Tokio task holds a single Redis `PSUBSCRIBE order:track:*` connection and forwards deserialized events into a `DashMap<Uuid, tokio::sync::broadcast::Sender<TrackingEvent>>`. Hundreds of concurrent SSE clients share 1 Redis connection.
- **Phase-Aware ETA:**
  - Road distance: `d_road = 1.35 * haversine(a, b)` (urban detour factor).
  - Speed: rider EMA speed clamped to `[12, 40]` km/h (default `22 km/h`).
  - `PLACED`/`ACCEPTED`: prep estimate (900s) + `d_road(restaurant → dropoff) / 22 km/h`.
  - `READY` (assigned): `d_road(rider → restaurant) / speed + 120s pickup buffer + d_road(restaurant → dropoff) / speed`.
  - `PICKED_UP`: `d_road(rider → dropoff) / speed` (min 30s if > 50m away).
  - `DELIVERED`: `0`.

## 7. Payment Webhook Security

1. Axum extracts raw `Bytes` prior to JSON deserialization.
2. Parses `X-Signature: t=<unix_sec>,v1=<hex>`.
3. Enforces `|now - t| <= 300s` replay window (`401` if stale/future).
4. Computes `HMAC-SHA256(PAYMENT_WEBHOOK_SECRET, "{t}.{raw_body}")` and compares against `v1` using `subtle::ConstantTimeEq`.
5. Deduplicates `event.id` via `INSERT INTO processed_webhooks ... ON CONFLICT (event_id) DO NOTHING`. Duplicate deliveries return `200 OK` without mutating order state.
6. Valid `payment.succeeded` atomically sets `payment_status = 'PAID'` and transitions `PLACED → ACCEPTED`.

## 8. Grounded AI Support & Delay Classifier

`POST /api/support/ask` exposes three read-only tools to the LLM:
- `get_order_state(order_id)` — status, payment status, timestamps, elapsed time in current state.
- `get_live_tracking(order_id)` — rider assignment, last ping age, online status, distance, ETA.
- `get_dispatch_telemetry(order_id)` — total offers, expired offers, active pending offer.

A deterministic **ops delay classifier** evaluates those same facts into one of: `ON_TIME`, `PAYMENT_PENDING`, `RESTAURANT_PREP_DELAY`, `NO_RIDER_AVAILABLE`, `RIDER_OFFLINE`, `RIDER_PICKUP_DELAY`, `TRANSIT_DELAY`, `CANCELLED`, `DELIVERED`. The LLM is constrained to answer strictly from tool outputs and persisted to `support_classifications`. If `LLM_API_KEY` is unset or the upstream API times out, a deterministic renderer answers from the identical tool outputs so the endpoint never fails or hallucinates.

## 9. Bonus Subsystems

- **Route-Aware Batching (2 orders / 1 rider):** Dispatch considers riders with `active_order_count = 1` (< `capacity`) when pickup distance `<= 1.5 km` and best-stop-order detour `<= 2.5 km` (relaxed to `3.5 km` under surge).
- **Surge-Aware Assignment:** Computes `surge_ratio = unassigned_ready_orders / max(1, free_rider_slots)` every 10s. Above `1.2`, widens initial search radius (`3 → 5 km`), orders dispatch priority by wait time, and relaxes batching thresholds.
- **Actor-Keyed Rate Limiting:** Redis Lua sliding-window limiter keyed by `jwt.sub` (never raw IP alone, so multi-actor simulators from one host are not falsely throttled). Returns `429` with `Retry-After` and `X-RateLimit-*` headers. `/api/eval/actors` and `/api/payments/webhook` are exempt.

<p align="center">
  <img src="../.github/assets/tomato_footer.svg" alt="Tomato Live" width="100%">
</p>
