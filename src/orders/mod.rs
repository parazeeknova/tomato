//! Order state machine, PostgreSQL 19 idempotency, and CRUD routes.

pub mod models;
pub mod state_machine;

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{AuthUser, Role};
use crate::error::{AppError, AppJson, AppPath};
use crate::eval::GeoPoint;
use crate::orders::models::{
    CreateOrderRequest, MAX_IDEMPOTENCY_KEY_LEN, OrderResponse, OrderRow, UpdateOrderStatusRequest,
    compute_order_total, compute_request_hash, resolve_dropoff,
};
use crate::orders::state_machine::{
    OrderStatus, PaymentStatus, TransitionOutcome, validate_transition,
};

const IDEMPOTENCY_HEADER: &str = "idempotency-key";

fn extract_idempotency_key(headers: &HeaderMap) -> Result<&str, AppError> {
    let raw = headers
        .get(IDEMPOTENCY_HEADER)
        .ok_or_else(|| {
            AppError::bad_request(
                "MISSING_IDEMPOTENCY_KEY",
                "Idempotency-Key header is required",
            )
        })?
        .to_str()
        .map_err(|_| {
            AppError::bad_request(
                "INVALID_IDEMPOTENCY_KEY",
                "Idempotency-Key header must contain valid ASCII/UTF-8 text",
            )
        })?
        .trim();

    if raw.is_empty() || raw.len() > MAX_IDEMPOTENCY_KEY_LEN {
        return Err(AppError::bad_request(
            "INVALID_IDEMPOTENCY_KEY",
            format!("Idempotency-Key must be 1..={MAX_IDEMPOTENCY_KEY_LEN} characters"),
        ));
    }

    Ok(raw)
}

/// Publishes a lightweight tracking update event to Redis Pub/Sub (best-effort after DB commit).
pub async fn publish_tracking_event(redis: &redis::aio::ConnectionManager, order: &OrderResponse) {
    let payload = json!({
        "order_id": order.id,
        "status": order.status,
        "payment_status": order.payment_status,
        "rider_id": order.rider_id,
        "timestamp": Utc::now(),
    });
    let channel = format!("order:track:{}", order.id);
    let mut conn = redis.clone();
    if let Err(err) = redis::cmd("PUBLISH")
        .arg(&channel)
        .arg(payload.to_string())
        .query_async::<i64>(&mut conn)
        .await
    {
        tracing::warn!(order_id = %order.id, error = %err, "failed to publish tracking event");
    }
}

/// Enqueues an order onto `dispatch:stream` (bounded with `MAXLEN ~ 10000` so stream memory stays
/// bounded under sustained traffic). Returns `true` if `XADD` succeeded.
pub async fn enqueue_dispatch_stream(
    redis: &redis::aio::ConnectionManager,
    order_id: Uuid,
) -> bool {
    let mut conn = redis.clone();
    if let Err(err) = redis::cmd("XADD")
        .arg("dispatch:stream")
        .arg("MAXLEN")
        .arg("~")
        .arg(10_000)
        .arg("*")
        .arg("order_id")
        .arg(order_id.to_string())
        .query_async::<String>(&mut conn)
        .await
    {
        tracing::error!(order_id = %order_id, error = %err, "failed to enqueue order onto dispatch:stream; intent retained in order_events for retry");
        return false;
    }
    true
}

async fn mark_dispatch_enqueued(db: &PgPool, event_id: i64) {
    if let Err(err) = sqlx::query(
        "UPDATE order_events \
         SET metadata = jsonb_set(metadata, '{dispatch_enqueue_pending}', 'false'::jsonb) \
         WHERE id = $1",
    )
    .bind(event_id)
    .execute(db)
    .await
    {
        tracing::warn!(event_id, error = %err, "failed to clear dispatch_enqueue_pending flag");
    }
}

/// Retries durable `dispatch_enqueue_pending` intents persisted when `READY` committed while
/// Redis `XADD` was unavailable. Clears stale intents for orders that are no longer `READY` and
/// unassigned.
///
/// # Errors
///
/// Returns [`AppError`] if querying PostgreSQL fails.
pub async fn flush_pending_dispatch_enqueues(
    db: &PgPool,
    redis: &redis::aio::ConnectionManager,
) -> Result<usize, AppError> {
    let pending: Vec<(i64, Uuid, String, Option<Uuid>)> = sqlx::query_as(
        "SELECT e.id, e.order_id, o.status, o.rider_id \
         FROM order_events e \
         JOIN orders o ON o.id = e.order_id \
         WHERE e.to_status = 'READY' \
           AND e.metadata->>'dispatch_enqueue_pending' = 'true' \
         ORDER BY e.id ASC \
         LIMIT 100",
    )
    .fetch_all(db)
    .await?;

    let mut flushed = 0usize;
    for (event_id, order_id, status, rider_id) in pending {
        if status != "READY" || rider_id.is_some() {
            mark_dispatch_enqueued(db, event_id).await;
            continue;
        }
        if enqueue_dispatch_stream(redis, order_id).await {
            mark_dispatch_enqueued(db, event_id).await;
            flushed += 1;
        }
    }

    Ok(flushed)
}

/// Spawns a background task that periodically retries persisted `dispatch_enqueue_pending` intents.
#[must_use]
pub fn spawn_dispatch_outbox_flusher(
    db: PgPool,
    redis: redis::aio::ConnectionManager,
    shutdown: tokio_util::sync::CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                () = shutdown.cancelled() => {
                    tracing::debug!("dispatch outbox flusher stopped");
                    break;
                }
                _ = tick.tick() => {
                    match flush_pending_dispatch_enqueues(&db, &redis).await {
                        Ok(n) if n > 0 => {
                            tracing::info!(flushed = n, "retried pending dispatch stream enqueues");
                        },
                        Ok(_) => {},
                        Err(err) => {
                            tracing::warn!(error = %err, "dispatch outbox flush cycle failed");
                        },
                    }
                }
            }
        }
    })
}

async fn remove_rider_active_order(
    redis: &redis::aio::ConnectionManager,
    rider_id: Uuid,
    order_id: Uuid,
) {
    let key = format!("rider:active_orders:{rider_id}");
    let mut conn = redis.clone();
    if let Err(err) = redis::cmd("SREM")
        .arg(&key)
        .arg(order_id.to_string())
        .query_async::<i64>(&mut conn)
        .await
    {
        tracing::warn!(order_id = %order_id, rider_id = %rider_id, error = %err, "failed to remove active order from Redis set");
    }
}

fn check_idempotency_replay(
    existing_hash: &str,
    existing_status: i32,
    existing_body: Value,
    incoming_hash: &str,
) -> Result<Response, AppError> {
    if existing_hash != incoming_hash {
        return Err(AppError::Conflict {
            code: "IDEMPOTENCY_CONFLICT",
            message: "Idempotency-Key was already used with a different request payload".to_owned(),
            details: json!({}),
        });
    }

    let status = u16::try_from(existing_status)
        .ok()
        .and_then(|s| StatusCode::from_u16(s).ok())
        .unwrap_or(StatusCode::CREATED);

    Ok((status, Json(existing_body)).into_response())
}

async fn claim_idempotency_or_insert(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: AuthUser,
    idempotency_key: &str,
    request_hash: &str,
    order: &OrderResponse,
) -> Result<Option<Response>, AppError> {
    let response_json = serde_json::to_value(order).map_err(AppError::internal)?;

    sqlx::query(
        "INSERT INTO order_events (order_id, from_status, to_status, actor_id, actor_role, metadata) \
         VALUES ($1, NULL, 'PLACED', $2, $3, $4)",
    )
    .bind(order.id)
    .bind(user.id)
    .bind(user.role.as_str())
    .bind(json!({ "idempotency_key": idempotency_key }))
    .execute(&mut **tx)
    .await?;

    // PostgreSQL 19 ON CONFLICT ... DO SELECT FOR UPDATE guarantees atomic claim-or-read.
    let (claimed_hash, claimed_status, claimed_body): (String, i32, Value) = sqlx::query_as(
        "INSERT INTO idempotency_keys \
         (actor_id, idempotency_key, request_hash, response_status, response_body, order_id) \
         VALUES ($1, $2, $3, $4, $5, $6) \
         ON CONFLICT (actor_id, idempotency_key) DO SELECT FOR UPDATE \
         RETURNING request_hash, response_status, response_body",
    )
    .bind(user.id)
    .bind(idempotency_key)
    .bind(request_hash)
    .bind(i32::from(StatusCode::CREATED.as_u16()))
    .bind(&response_json)
    .bind(order.id)
    .fetch_one(&mut **tx)
    .await?;

    if claimed_body != response_json {
        return Ok(Some(check_idempotency_replay(
            &claimed_hash,
            claimed_status,
            claimed_body,
            request_hash,
        )?));
    }

    Ok(None)
}

/// Creates a new order with strict PostgreSQL 19 idempotency.
///
/// Requires `Idempotency-Key` header and `customer` or `admin` role.
#[utoipa::path(
    post,
    path = "/api/orders",
    tag = "orders",
    params(
        (
            "Idempotency-Key" = String,
            Header,
            description = "Unique idempotency key per actor (1..=256 characters)",
            min_length = 1,
            max_length = 256
        )
    ),
    request_body = CreateOrderRequest,
    responses(
        (status = 201, description = "Order created (or replayed)", body = OrderResponse),
        (status = 400, description = "Invalid input or missing Idempotency-Key", body = crate::error::ErrorEnvelope),
        (status = 401, description = "Unauthorized", body = crate::error::ErrorEnvelope),
        (status = 403, description = "Forbidden role", body = crate::error::ErrorEnvelope),
        (status = 404, description = "Restaurant not found", body = crate::error::ErrorEnvelope),
        (status = 409, description = "Idempotency conflict", body = crate::error::ErrorEnvelope)
    )
)]
async fn create_order(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
    AppJson(req): AppJson<CreateOrderRequest>,
) -> Result<Response, AppError> {
    user.require_roles(&[Role::Customer, Role::Admin])?;
    let idempotency_key = extract_idempotency_key(&headers)?.to_owned();
    let total = compute_order_total(&req)?;
    let request_hash = compute_request_hash(&req, total)?;
    let items_json = serde_json::to_value(&req.items).map_err(AppError::internal)?;

    let mut tx = state.db.begin().await?;

    // Serialize concurrent identical (actor_id, idempotency_key) calls in a separate statement so
    // the subsequent SELECT takes a fresh READ COMMITTED snapshot after acquiring the lock.
    let lock_key = format!("{}:{idempotency_key}", user.id);
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(&lock_key)
        .execute(&mut *tx)
        .await?;

    let existing: Option<(String, i32, Value)> = sqlx::query_as(
        "SELECT request_hash, response_status, response_body \
         FROM idempotency_keys \
         WHERE actor_id = $1 AND idempotency_key = $2 \
         FOR UPDATE",
    )
    .bind(user.id)
    .bind(&idempotency_key)
    .fetch_optional(&mut *tx)
    .await?;

    if let Some((stored_hash, stored_status, stored_body)) = existing {
        tx.commit().await?;
        return check_idempotency_replay(&stored_hash, stored_status, stored_body, &request_hash);
    }

    // Validate explicit dropoff coordinates only for new orders so conflicting idempotency
    // replays preserve the documented 409 IDEMPOTENCY_CONFLICT response.
    let explicit_dropoff = if let Some(point) = req.dropoff {
        Some(resolve_dropoff(
            GeoPoint { lat: 0.0, lng: 0.0 },
            Some(point),
        )?)
    } else {
        None
    };

    // Fold restaurant existence check + pickup coord lookup directly into the INSERT.
    let row: Option<OrderRow> = sqlx::query_as(
        "INSERT INTO orders (customer_id, restaurant_id, status, payment_status, total, items, \
         pickup_lat, pickup_lng, dropoff_lat, dropoff_lng) \
         SELECT $1, r.id, 'PLACED', 'PENDING', $3, $4, r.lat, r.lng, \
                COALESCE($5::DOUBLE PRECISION, LEAST($7::DOUBLE PRECISION, GREATEST(-$7::DOUBLE PRECISION, r.lat + $8::DOUBLE PRECISION))), \
                COALESCE($6::DOUBLE PRECISION, (r.lng + $8::DOUBLE PRECISION + 180.0) - 360.0 * FLOOR((r.lng + $8::DOUBLE PRECISION + 180.0) / 360.0) - 180.0) \
         FROM restaurants r \
         WHERE r.id = $2 \
         RETURNING id, customer_id, restaurant_id, rider_id, status, payment_status, total, items, \
         pickup_lat, pickup_lng, dropoff_lat, dropoff_lng, batched, \
         placed_at, accepted_at, ready_at, assigned_at, picked_up_at, delivered_at, cancelled_at",
    )
    .bind(user.id)
    .bind(req.restaurant_id)
    .bind(total)
    .bind(&items_json)
    .bind(explicit_dropoff.map(|p| p.lat))
    .bind(explicit_dropoff.map(|p| p.lng))
    .bind(crate::eval::REDIS_MAX_LAT)
    .bind(models::DEFAULT_DROPOFF_OFFSET_DEG)
    .fetch_optional(&mut *tx)
    .await?;

    let Some(row) = row else {
        return Err(AppError::not_found("Restaurant not found"));
    };

    let order = row.into_response()?;
    let replay =
        claim_idempotency_or_insert(&mut tx, user, &idempotency_key, &request_hash, &order).await?;
    tx.commit().await?;

    if let Some(resp) = replay {
        return Ok(resp);
    }

    tracing::info!(
        order_id = %order.id,
        customer_id = %order.customer_id,
        restaurant_id = %order.restaurant_id,
        total = order.total,
        "order created"
    );
    publish_tracking_event(&state.redis, &order).await;

    Ok((StatusCode::CREATED, Json(order)).into_response())
}

/// Fetches an order by ID (owning customer, owning restaurant, assigned rider, or `admin`).
#[utoipa::path(
    get,
    path = "/api/orders/{id}",
    tag = "orders",
    params(("id" = Uuid, Path, description = "Order UUID")),
    responses(
        (status = 200, description = "Order details", body = OrderResponse),
        (status = 400, description = "Invalid order UUID", body = crate::error::ErrorEnvelope),
        (status = 401, description = "Unauthorized", body = crate::error::ErrorEnvelope),
        (status = 403, description = "Forbidden", body = crate::error::ErrorEnvelope),
        (status = 404, description = "Order not found", body = crate::error::ErrorEnvelope)
    )
)]
async fn get_order(
    State(state): State<AppState>,
    user: AuthUser,
    AppPath(id): AppPath<Uuid>,
) -> Result<Json<OrderResponse>, AppError> {
    let Some(row) = OrderRow::fetch_by_id(&state.db, id).await? else {
        return Err(AppError::not_found("Order not found"));
    };

    user.require_order_participant(row.customer_id, row.restaurant_id, row.rider_id)?;
    Ok(Json(row.into_response()?))
}

async fn apply_post_commit_effects(
    db: &PgPool,
    redis: &redis::aio::ConnectionManager,
    order: &OrderResponse,
    release_rider: bool,
    dispatch_event_id: Option<i64>,
) {
    if release_rider && let Some(rider_id) = order.rider_id {
        remove_rider_active_order(redis, rider_id, order.id).await;
    }
    if let Some(event_id) = dispatch_event_id
        && enqueue_dispatch_stream(redis, order.id).await
    {
        mark_dispatch_enqueued(db, event_id).await;
    }
    publish_tracking_event(redis, order).await;
}

/// Transitions an order status while enforcing RBAC, legal state transitions, and sacred lock order
/// (`dispatch_offers` → `orders` → `riders`).
#[utoipa::path(
    post,
    path = "/api/orders/{id}/status",
    tag = "orders",
    params(("id" = Uuid, Path, description = "Order UUID")),
    request_body = UpdateOrderStatusRequest,
    responses(
        (status = 200, description = "Order status updated", body = OrderResponse),
        (status = 400, description = "Invalid order UUID or payload", body = crate::error::ErrorEnvelope),
        (status = 401, description = "Unauthorized", body = crate::error::ErrorEnvelope),
        (status = 403, description = "Forbidden", body = crate::error::ErrorEnvelope),
        (status = 404, description = "Order not found", body = crate::error::ErrorEnvelope),
        (status = 409, description = "Invalid state transition or payment required", body = crate::error::ErrorEnvelope)
    )
)]
#[allow(clippy::too_many_lines)]
async fn update_order_status(
    State(state): State<AppState>,
    user: AuthUser,
    AppPath(id): AppPath<Uuid>,
    AppJson(req): AppJson<UpdateOrderStatusRequest>,
) -> Result<Json<OrderResponse>, AppError> {
    let mut tx = state.db.begin().await?;

    // Sacred lock order (AGENTS.md §4): dispatch_offers -> orders -> riders.
    // Lock any pending offers for this order FIRST when transitioning to CANCELLED.
    if req.status == OrderStatus::Cancelled {
        sqlx::query(
            "SELECT id FROM dispatch_offers WHERE order_id = $1 AND status = 'PENDING' FOR UPDATE",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
    }

    let Some(row) = OrderRow::fetch_for_update(&mut *tx, id).await? else {
        return Err(AppError::not_found("Order not found"));
    };

    user.require_order_participant(row.customer_id, row.restaurant_id, row.rider_id)?;

    let current = row
        .status
        .parse::<OrderStatus>()
        .map_err(|err| AppError::internal(std::io::Error::other(err)))?;
    let payment = row
        .payment_status
        .parse::<PaymentStatus>()
        .map_err(|err| AppError::internal(std::io::Error::other(err)))?;

    let outcome = validate_transition(
        current,
        req.status,
        payment,
        user.role,
        row.rider_id.is_some(),
    )?;

    let (enqueue_dispatch, release_rider, cancel_pending_offers) = match outcome {
        TransitionOutcome::NoOpIdempotent => {
            tx.commit().await?;
            return Ok(Json(row.into_response()?));
        },
        TransitionOutcome::Apply {
            enqueue_dispatch,
            release_rider,
            cancel_pending_offers,
        } => (enqueue_dispatch, release_rider, cancel_pending_offers),
    };

    if cancel_pending_offers {
        sqlx::query(
            "UPDATE dispatch_offers \
             SET status = 'CANCELLED', responded_at = NOW() \
             WHERE order_id = $1 AND status = 'PENDING'",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
    }

    let updated_row: OrderRow = sqlx::query_as(
        "UPDATE orders SET \
            status = $2, \
            accepted_at = CASE WHEN $2 = 'ACCEPTED' THEN COALESCE(accepted_at, NOW()) ELSE accepted_at END, \
            ready_at = CASE WHEN $2 = 'READY' THEN COALESCE(ready_at, NOW()) ELSE ready_at END, \
            picked_up_at = CASE WHEN $2 = 'PICKED_UP' THEN COALESCE(picked_up_at, NOW()) ELSE picked_up_at END, \
            delivered_at = CASE WHEN $2 = 'DELIVERED' THEN COALESCE(delivered_at, NOW()) ELSE delivered_at END, \
            cancelled_at = CASE WHEN $2 = 'CANCELLED' THEN COALESCE(cancelled_at, NOW()) ELSE cancelled_at END \
         WHERE id = $1 \
         RETURNING id, customer_id, restaurant_id, rider_id, status, payment_status, total, items, \
         pickup_lat, pickup_lng, dropoff_lat, dropoff_lng, batched, \
         placed_at, accepted_at, ready_at, assigned_at, picked_up_at, delivered_at, cancelled_at",
    )
        .bind(id)
        .bind(req.status.as_str())
        .fetch_one(&mut *tx)
        .await?;

    // Lock order step 3: update riders last.
    if release_rider && let Some(rider_id) = updated_row.rider_id {
        sqlx::query(
            "UPDATE riders \
             SET active_order_count = active_order_count - 1 \
             WHERE id = $1 AND active_order_count > 0",
        )
        .bind(rider_id)
        .execute(&mut *tx)
        .await?;
    }

    let event_metadata = if enqueue_dispatch {
        json!({ "dispatch_enqueue_pending": true })
    } else {
        json!({})
    };

    let event_id: i64 = sqlx::query_scalar(
        "INSERT INTO order_events (order_id, from_status, to_status, actor_id, actor_role, metadata) \
         VALUES ($1, $2, $3, $4, $5, $6) \
         RETURNING id",
    )
    .bind(id)
    .bind(current.as_str())
    .bind(req.status.as_str())
    .bind(user.id)
    .bind(user.role.as_str())
    .bind(event_metadata)
    .fetch_one(&mut *tx)
    .await?;

    tx.commit().await?;

    let order = updated_row.into_response()?;
    tracing::info!(
        order_id = %order.id,
        from_status = %current,
        to_status = %order.status,
        actor_id = %user.id,
        actor_role = %user.role,
        "order status updated"
    );

    // Run post-commit effects in a spawned task so an HTTP timeout or client disconnect cannot
    // cancel dispatch enqueue, rider release, or tracking publication after DB commit.
    let dispatch_event_id = enqueue_dispatch.then_some(event_id);
    let db = state.db.clone();
    let redis = state.redis.clone();
    let wake = state.dispatch_wake.clone();
    let order_for_task = order.clone();
    let post_commit = tokio::spawn(async move {
        apply_post_commit_effects(
            &db,
            &redis,
            &order_for_task,
            release_rider,
            dispatch_event_id,
        )
        .await;
        if release_rider {
            wake.notify_one();
        }
    });
    let _ = post_commit.await;

    Ok(Json(order))
}

/// Summary row returned by `GET /api/orders`.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct OrderSummary {
    /// Order UUID.
    pub id: Uuid,
    /// Current lifecycle status.
    pub status: OrderStatus,
    /// Current payment status.
    pub payment_status: PaymentStatus,
    /// Order total amount.
    pub total: f64,
    /// Placement timestamp.
    pub placed_at: DateTime<Utc>,
}

/// Response body for `GET /api/orders`.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ListOrdersResponse {
    /// Recent orders accessible to the authenticated actor (newest first, up to 25).
    pub orders: Vec<OrderSummary>,
}

/// Lists recent orders accessible to the authenticated actor (newest first, up to 25).
#[utoipa::path(
    get,
    path = "/api/orders",
    tag = "orders",
    responses(
        (status = 200, description = "Recent accessible orders", body = ListOrdersResponse),
        (status = 401, description = "Unauthorized", body = crate::error::ErrorEnvelope)
    )
)]
async fn list_orders(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<Json<ListOrdersResponse>, AppError> {
    let rows: Vec<(Uuid, String, String, f64, DateTime<Utc>)> = match user.role {
        Role::Customer => {
            sqlx::query_as(
                "SELECT id, status, payment_status, total, placed_at \
                 FROM orders WHERE customer_id = $1 \
                 ORDER BY placed_at DESC LIMIT 25",
            )
            .bind(user.id)
            .fetch_all(&state.db)
            .await?
        },
        Role::Restaurant => {
            sqlx::query_as(
                "SELECT id, status, payment_status, total, placed_at \
                 FROM orders WHERE restaurant_id = $1 \
                 ORDER BY placed_at DESC LIMIT 25",
            )
            .bind(user.id)
            .fetch_all(&state.db)
            .await?
        },
        Role::Rider => {
            sqlx::query_as(
                "SELECT id, status, payment_status, total, placed_at \
                 FROM orders WHERE rider_id = $1 \
                 ORDER BY placed_at DESC LIMIT 25",
            )
            .bind(user.id)
            .fetch_all(&state.db)
            .await?
        },
        Role::Admin => {
            sqlx::query_as(
                "SELECT id, status, payment_status, total, placed_at \
                 FROM orders ORDER BY placed_at DESC LIMIT 25",
            )
            .fetch_all(&state.db)
            .await?
        },
    };

    let mut orders = Vec::with_capacity(rows.len());
    for (id, status_s, payment_s, total, placed_at) in rows {
        let status = status_s
            .parse::<OrderStatus>()
            .map_err(|err| AppError::internal(std::io::Error::other(err)))?;
        let payment_status = payment_s
            .parse::<PaymentStatus>()
            .map_err(|err| AppError::internal(std::io::Error::other(err)))?;
        orders.push(OrderSummary {
            id,
            status,
            payment_status,
            total,
            placed_at,
        });
    }

    Ok(Json(ListOrdersResponse { orders }))
}

/// Registers order routes onto an [`OpenApiRouter`].
pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(list_orders, create_order))
        .routes(routes!(get_order, update_order_status))
}
