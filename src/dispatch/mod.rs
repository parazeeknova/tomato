//! Concurrent async dispatch engine: Redis Streams consumer, ZSET offer timeouts,
//! lock-ordered atomic accept, reconciler, route batching, and surge-aware assignment.

pub mod scoring;

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use redis::aio::ConnectionManager;
use serde::Serialize;
use serde_json::json;
use sqlx::PgPool;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use uuid::Uuid;

use crate::AppState;
use crate::auth::AuthUser;
use crate::dispatch::scoring::{SurgeSnapshot, evaluate_batch_detour_for_phase_km};
use crate::error::{AppError, AppPath};
use crate::eval::GeoPoint;
use crate::locations::{RIDERS_GEO_KEY, RIDERS_HEARTBEAT_KEY, haversine_km, now_epoch_ms};
use crate::orders::models::OrderRow;
use crate::orders::publish_tracking_event;

/// Redis Stream key carrying orders ready for dispatch.
pub const DISPATCH_STREAM_KEY: &str = "dispatch:stream";

/// Redis Stream consumer group name.
pub const DISPATCH_GROUP: &str = "dispatch-workers";

/// Redis ZSET key scheduling offer expiration timestamps (epoch ms).
pub const DISPATCH_TIMEOUTS_KEY: &str = "dispatch:timeouts";

/// Atomically pops up to `ARGV[2]` expired offer IDs from `KEYS[1]` with score `<= ARGV[1]`.
const POP_EXPIRED_LUA: &str = r"
local items = redis.call('ZRANGEBYSCORE', KEYS[1], '-inf', ARGV[1], 'LIMIT', 0, ARGV[2])
if #items > 0 then
    redis.call('ZREM', KEYS[1], unpack(items))
end
return items
";

/// Offer entry returned by `GET /api/riders/{id}/offers` (non-negotiable contract in `AGENTS.md`).
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RiderOfferItem {
    /// Dispatch offer UUID.
    pub offer_id: Uuid,
    /// Order UUID.
    pub order_id: Uuid,
}

/// Response body for `GET /api/riders/{id}/offers`.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RiderOffersResponse {
    /// Currently pending and unexpired offers for the rider.
    pub offers: Vec<RiderOfferItem>,
}

/// Response body for `POST /api/riders/{id}/offers/{offer_id}/accept`.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AcceptOfferResponse {
    /// Accepted offer UUID.
    pub offer_id: Uuid,
    /// Assigned order UUID.
    pub order_id: Uuid,
    /// Assigned rider UUID.
    pub rider_id: Uuid,
    /// Rider's updated active order count.
    pub active_order_count: i32,
    /// Whether this order was batched with an existing active order.
    pub batched: bool,
    /// Resulting order status (`"READY"`).
    pub status: String,
}

/// Fetches current city-wide surge state using any PostgreSQL executor (pool or transaction).
///
/// # Errors
///
/// Returns [`AppError`] on database failure.
pub async fn compute_surge_snapshot_with<'e, E>(executor: E) -> Result<SurgeSnapshot, AppError>
where
    E: sqlx::PgExecutor<'e>,
{
    let (unassigned_ready, free_slots): (i64, i64) = sqlx::query_as(
        "SELECT \
            (SELECT COUNT(*) FROM orders WHERE status = 'READY' AND rider_id IS NULL), \
            (SELECT COALESCE(SUM(GREATEST(capacity - active_order_count, 0)), 0)::BIGINT FROM riders)",
    )
    .fetch_one(executor)
    .await?;

    Ok(SurgeSnapshot::from_counts(unassigned_ready, free_slots))
}

/// Fetches current city-wide surge state from PostgreSQL.
///
/// # Errors
///
/// Returns [`AppError`] on database failure.
pub async fn compute_surge_snapshot(db: &PgPool) -> Result<SurgeSnapshot, AppError> {
    compute_surge_snapshot_with(db).await
}

/// Returns current surge telemetry (`GET /api/dispatch/surge`).
#[utoipa::path(
    get,
    path = "/api/dispatch/surge",
    tag = "dispatch",
    responses(
        (status = 200, description = "Current city-wide surge snapshot", body = SurgeSnapshot)
    )
)]
async fn get_surge(State(state): State<AppState>) -> Result<Json<SurgeSnapshot>, AppError> {
    Ok(Json(compute_surge_snapshot(&state.db).await?))
}

/// Lists pending, unexpired offers for a rider (`GET /api/riders/{id}/offers`).
#[utoipa::path(
    get,
    path = "/api/riders/{id}/offers",
    tag = "dispatch",
    params(("id" = Uuid, Path, description = "Rider UUID")),
    responses(
        (status = 200, description = "Pending unexpired offers", body = RiderOffersResponse),
        (status = 401, description = "Unauthorized", body = crate::error::ErrorEnvelope),
        (status = 403, description = "Forbidden", body = crate::error::ErrorEnvelope)
    )
)]
async fn list_rider_offers(
    State(state): State<AppState>,
    user: AuthUser,
    AppPath(rider_id): AppPath<Uuid>,
) -> Result<Json<RiderOffersResponse>, AppError> {
    user.require_roles(&[crate::auth::Role::Rider, crate::auth::Role::Admin])?;
    user.require_self_or_admin(rider_id)?;

    let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT id, order_id \
         FROM dispatch_offers \
         WHERE rider_id = $1 AND status = 'PENDING' AND expires_at > NOW() \
         ORDER BY created_at ASC",
    )
    .bind(rider_id)
    .fetch_all(&state.db)
    .await?;

    let offers = rows
        .into_iter()
        .map(|(offer_id, order_id)| RiderOfferItem { offer_id, order_id })
        .collect();

    Ok(Json(RiderOffersResponse { offers }))
}

/// Accepts a pending dispatch offer using strict lock ordering
/// (`dispatch_offers` → `orders` → `riders`).
#[utoipa::path(
    post,
    path = "/api/riders/{id}/offers/{offer_id}/accept",
    tag = "dispatch",
    params(
        ("id" = Uuid, Path, description = "Rider UUID"),
        ("offer_id" = Uuid, Path, description = "Offer UUID")
    ),
    responses(
        (status = 200, description = "Offer accepted and order assigned", body = AcceptOfferResponse),
        (status = 401, description = "Unauthorized", body = crate::error::ErrorEnvelope),
        (status = 403, description = "Forbidden", body = crate::error::ErrorEnvelope),
        (status = 404, description = "Offer not found", body = crate::error::ErrorEnvelope),
        (status = 409, description = "Offer expired, order assigned, or rider at capacity", body = crate::error::ErrorEnvelope)
    )
)]
#[allow(clippy::too_many_lines)]
async fn accept_offer(
    State(state): State<AppState>,
    user: AuthUser,
    AppPath((rider_id, offer_id)): AppPath<(Uuid, Uuid)>,
) -> Result<(StatusCode, Json<AcceptOfferResponse>), AppError> {
    user.require_roles(&[crate::auth::Role::Rider, crate::auth::Role::Admin])?;
    user.require_self_or_admin(rider_id)?;

    let mut tx = state.db.begin().await?;

    // Lock order step 1: dispatch_offers.
    let offer_row: Option<(Uuid, Uuid, String, bool)> = sqlx::query_as(
        "SELECT id, order_id, status, (expires_at > NOW()) AS is_fresh \
         FROM dispatch_offers \
         WHERE id = $1 AND rider_id = $2 \
         FOR UPDATE",
    )
    .bind(offer_id)
    .bind(rider_id)
    .fetch_optional(&mut *tx)
    .await?;

    let Some((_, order_id, offer_status, is_fresh)) = offer_row else {
        return Err(AppError::not_found("Dispatch offer not found"));
    };

    if offer_status != "PENDING" {
        let code = if offer_status == "EXPIRED" {
            "OFFER_EXPIRED"
        } else {
            "ORDER_ALREADY_ASSIGNED"
        };
        return Err(AppError::Conflict {
            code,
            message: format!("Offer is no longer pending (status: {offer_status})"),
            details: json!({ "offer_id": offer_id, "status": offer_status }),
        });
    }

    if !is_fresh {
        sqlx::query(
            "UPDATE dispatch_offers SET status = 'EXPIRED', responded_at = NOW() WHERE id = $1",
        )
        .bind(offer_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Err(AppError::Conflict {
            code: "OFFER_EXPIRED",
            message: "Dispatch offer has expired".to_owned(),
            details: json!({ "offer_id": offer_id, "order_id": order_id }),
        });
    }

    // Lock order step 2: orders.
    let order_row: Option<(String, Option<Uuid>)> =
        sqlx::query_as("SELECT status, rider_id FROM orders WHERE id = $1 FOR UPDATE")
            .bind(order_id)
            .fetch_optional(&mut *tx)
            .await?;

    let Some((order_status, existing_rider)) = order_row else {
        return Err(AppError::not_found("Order not found"));
    };

    if existing_rider.is_some() {
        return Err(AppError::Conflict {
            code: "ORDER_ALREADY_ASSIGNED",
            message: "Order is already assigned to another rider".to_owned(),
            details: json!({ "order_id": order_id }),
        });
    }

    if order_status != "READY" {
        return Err(AppError::Conflict {
            code: "INVALID_STATE_TRANSITION",
            message: format!("Order cannot be assigned from status {order_status}"),
            details: json!({ "order_id": order_id, "status": order_status }),
        });
    }

    // Capture surge before incrementing active_order_count so this acceptance cannot
    // self-activate the higher surge detour limit via its own provisional capacity use.
    let surge = compute_surge_snapshot_with(&mut *tx).await?;

    // Lock order step 3: riders (atomic capacity check + increment).
    let active_count: Option<i32> = sqlx::query_scalar(
        "UPDATE riders \
         SET active_order_count = active_order_count + 1 \
         WHERE id = $1 AND active_order_count < capacity \
         RETURNING active_order_count",
    )
    .bind(rider_id)
    .fetch_optional(&mut *tx)
    .await?;

    let Some(new_active_count) = active_count else {
        return Err(AppError::Conflict {
            code: "RIDER_AT_CAPACITY",
            message: "Rider is already at maximum active order capacity".to_owned(),
            details: json!({ "rider_id": rider_id }),
        });
    };

    let batched = new_active_count > 1;
    if batched {
        let existing: Option<(String, f64, f64, f64, f64)> = sqlx::query_as(
            "SELECT status, pickup_lat, pickup_lng, dropoff_lat, dropoff_lng \
             FROM orders \
             WHERE rider_id = $1 AND status IN ('READY', 'PICKED_UP') \
             ORDER BY assigned_at ASC NULLS LAST \
             LIMIT 1",
        )
        .bind(rider_id)
        .fetch_optional(&mut *tx)
        .await?;

        let candidate_order: (f64, f64, f64, f64) = sqlx::query_as(
            "SELECT pickup_lat, pickup_lng, dropoff_lat, dropoff_lng FROM orders WHERE id = $1",
        )
        .bind(order_id)
        .fetch_one(&mut *tx)
        .await?;

        if let Some((ex_status, ex_p_lat, ex_p_lng, ex_d_lat, ex_d_lng)) = existing {
            let ex_pickup = GeoPoint {
                lat: ex_p_lat,
                lng: ex_p_lng,
            };
            let ex_dropoff = GeoPoint {
                lat: ex_d_lat,
                lng: ex_d_lng,
            };
            let new_pickup = GeoPoint {
                lat: candidate_order.0,
                lng: candidate_order.1,
            };
            let new_dropoff = GeoPoint {
                lat: candidate_order.2,
                lng: candidate_order.3,
            };
            let rider_loc = crate::locations::read_rider_meta(&state.redis, rider_id)
                .await
                .map_or(ex_pickup, |(loc, ..)| loc);
            let compatible = evaluate_batch_detour_for_phase_km(
                rider_loc,
                ex_pickup,
                ex_dropoff,
                ex_status == "PICKED_UP",
                new_pickup,
                new_dropoff,
                surge.batch_detour_limit_km,
            );
            if compatible.is_none() {
                sqlx::query(
                    "UPDATE riders SET active_order_count = GREATEST(active_order_count - 1, 0) \
                     WHERE id = $1",
                )
                .bind(rider_id)
                .execute(&mut *tx)
                .await?;
                sqlx::query(
                    "UPDATE dispatch_offers SET status = 'EXPIRED', responded_at = NOW() \
                     WHERE id = $1",
                )
                .bind(offer_id)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                state.dispatch_wake.notify_one();
                return Err(AppError::Conflict {
                    code: "BATCH_INCOMPATIBLE",
                    message: "Order cannot be batched with the rider's current active route"
                        .to_owned(),
                    details: json!({ "order_id": order_id, "rider_id": rider_id }),
                });
            }
        }
    }

    sqlx::query(
        "UPDATE dispatch_offers SET status = 'ACCEPTED', responded_at = NOW() WHERE id = $1",
    )
    .bind(offer_id)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "UPDATE dispatch_offers \
         SET status = 'CANCELLED', responded_at = NOW() \
         WHERE order_id = $1 AND id <> $2 AND status = 'PENDING'",
    )
    .bind(order_id)
    .bind(offer_id)
    .execute(&mut *tx)
    .await?;

    let updated_order: OrderRow = sqlx::query_as(
        "UPDATE orders SET rider_id = $2, assigned_at = NOW(), batched = $3 \
         WHERE id = $1 \
         RETURNING id, customer_id, restaurant_id, rider_id, status, payment_status, total, items, \
         pickup_lat, pickup_lng, dropoff_lat, dropoff_lng, batched, \
         placed_at, accepted_at, ready_at, assigned_at, picked_up_at, delivered_at, cancelled_at",
    )
    .bind(order_id)
    .bind(rider_id)
    .bind(batched)
    .fetch_one(&mut *tx)
    .await?;

    sqlx::query(
        "INSERT INTO order_events (order_id, from_status, to_status, actor_id, actor_role, metadata) \
         VALUES ($1, 'READY', 'READY', $2, $3, $4)",
    )
    .bind(order_id)
    .bind(user.id)
    .bind(user.role.as_str())
    .bind(json!({ "event": "RIDER_ASSIGNED", "offer_id": offer_id, "batched": batched }))
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    let order_resp = updated_order.into_response()?;

    // Post-commit Redis updates (active order set + remove timeout + Pub/Sub).
    // Spawned so cancellation by the HTTP timeout or client disconnect cannot drop the
    // follow-up work; awaiting the handle preserves immediate visibility on normal requests.
    let mut conn = state.redis.clone();
    let wake = state.dispatch_wake.clone();
    let order_for_task = order_resp.clone();
    let post_commit = tokio::spawn(async move {
        let mut pipe = redis::pipe();
        pipe.cmd("SADD")
            .arg(format!("rider:active_orders:{rider_id}"))
            .arg(order_id.to_string())
            .ignore();
        pipe.cmd("ZREM")
            .arg(DISPATCH_TIMEOUTS_KEY)
            .arg(offer_id.to_string())
            .ignore();
        if let Err(err) = pipe.query_async::<()>(&mut conn).await {
            tracing::warn!(order_id = %order_id, rider_id = %rider_id, error = %err, "failed to update Redis post-accept; reconciler will repair membership");
            wake.notify_one();
        }
        publish_tracking_event(&conn, &order_for_task).await;
    });
    let _ = post_commit.await;

    tracing::info!(
        offer_id = %offer_id,
        order_id = %order_id,
        rider_id = %rider_id,
        active_order_count = new_active_count,
        batched,
        "dispatch offer accepted"
    );

    Ok((
        StatusCode::OK,
        Json(AcceptOfferResponse {
            offer_id,
            order_id,
            rider_id,
            active_order_count: new_active_count,
            batched,
            status: order_resp.status.to_string(),
        }),
    ))
}

async fn filter_online_geo_candidates(
    redis: &ConnectionManager,
    pickup: GeoPoint,
    radius_km: f64,
    count: usize,
    rider_offline_ms: u64,
    excluded: &HashSet<Uuid>,
) -> Result<(Vec<(Uuid, GeoPoint)>, usize), AppError> {
    let mut conn = redis.clone();
    // GEOSEARCH requires LONGITUDE FIRST, LATITUDE SECOND.
    let raw: Vec<(String, (String, String))> = redis::cmd("GEOSEARCH")
        .arg(RIDERS_GEO_KEY)
        .arg("FROMLONLAT")
        .arg(pickup.lng)
        .arg(pickup.lat)
        .arg("BYRADIUS")
        .arg(radius_km)
        .arg("km")
        .arg("ASC")
        .arg("COUNT")
        .arg(count)
        .arg("WITHCOORD")
        .query_async(&mut conn)
        .await?;

    let raw_len = raw.len();
    let mut parsed = Vec::with_capacity(raw_len);
    for (member, (lng_s, lat_s)) in raw {
        let Ok(id) = Uuid::parse_str(&member) else {
            continue;
        };
        if excluded.contains(&id) {
            continue;
        }
        let (Ok(lng), Ok(lat)) = (lng_s.parse::<f64>(), lat_s.parse::<f64>()) else {
            continue;
        };
        parsed.push((id, GeoPoint { lat, lng }));
    }

    if parsed.is_empty() {
        return Ok((Vec::new(), raw_len));
    }

    // Zero-lag read-time heartbeat filter in one pipelined round-trip.
    let mut pipe = redis::pipe();
    for (id, _) in &parsed {
        pipe.cmd("ZSCORE")
            .arg(RIDERS_HEARTBEAT_KEY)
            .arg(id.to_string());
    }
    let scores: Vec<Option<f64>> = pipe.query_async(&mut conn).await?;

    #[allow(clippy::cast_precision_loss)]
    let now_ms = now_epoch_ms() as f64;
    #[allow(clippy::cast_precision_loss)]
    let max_age_ms = rider_offline_ms as f64;

    let online = parsed
        .into_iter()
        .zip(scores)
        .filter_map(|((id, loc), score)| {
            let hb = score?;
            (now_ms - hb <= max_age_ms).then_some((id, loc))
        })
        .collect();

    Ok((online, raw_len))
}

async fn pick_best_candidate(
    db: &PgPool,
    candidates: &[(Uuid, GeoPoint)],
    new_pickup: GeoPoint,
    new_dropoff: GeoPoint,
    detour_limit_km: f64,
) -> Result<Option<Uuid>, AppError> {
    if candidates.is_empty() {
        return Ok(None);
    }

    let ids: Vec<Uuid> = candidates.iter().map(|(id, _)| *id).collect();
    let eligible_rows: Vec<(Uuid, i32, i32)> = sqlx::query_as(
        "SELECT r.id, r.capacity, r.active_order_count \
         FROM riders r \
         WHERE r.id = ANY($1) \
           AND r.active_order_count + ( \
               SELECT COUNT(*) FROM dispatch_offers d \
               JOIN orders o ON o.id = d.order_id \
               WHERE d.rider_id = r.id AND d.status = 'PENDING' AND d.expires_at > NOW() \
                 AND o.status = 'READY' AND o.rider_id IS NULL \
           ) < r.capacity",
    )
    .bind(&ids)
    .fetch_all(db)
    .await?;

    if eligible_rows.is_empty() {
        return Ok(None);
    }

    let rider_state: HashMap<Uuid, (i32, i32)> = eligible_rows
        .into_iter()
        .map(|(id, cap, active)| (id, (cap, active)))
        .collect();

    // Load active orders for busy candidates so we can run phase- and route-aware batch scoring.
    let busy_ids: Vec<Uuid> = rider_state
        .iter()
        .filter(|(_, (_, active))| *active > 0)
        .map(|(id, _)| *id)
        .collect();

    let mut active_orders_by_rider: HashMap<Uuid, (bool, GeoPoint, GeoPoint)> = HashMap::new();
    if !busy_ids.is_empty() {
        let rows: Vec<(Uuid, String, f64, f64, f64, f64)> = sqlx::query_as(
            "SELECT rider_id, status, pickup_lat, pickup_lng, dropoff_lat, dropoff_lng \
             FROM orders \
             WHERE rider_id = ANY($1) AND status IN ('READY', 'PICKED_UP')",
        )
        .bind(&busy_ids)
        .fetch_all(db)
        .await?;
        for (rider_id, status, p_lat, p_lng, d_lat, d_lng) in rows {
            active_orders_by_rider.entry(rider_id).or_insert((
                status == "PICKED_UP",
                GeoPoint {
                    lat: p_lat,
                    lng: p_lng,
                },
                GeoPoint {
                    lat: d_lat,
                    lng: d_lng,
                },
            ));
        }
    }

    // Prefer nearest free rider; otherwise allow route-compatible batched rider.
    let mut best_free: Option<(f64, Uuid)> = None;
    let mut best_batch: Option<(f64, Uuid)> = None;

    for (id, loc) in candidates {
        let Some((_, active)) = rider_state.get(id) else {
            continue;
        };
        if *active == 0 {
            let dist = haversine_km(*loc, new_pickup);
            if best_free.is_none_or(|(best_d, _)| dist < best_d) {
                best_free = Some((dist, *id));
            }
        } else if let Some((picked_up, ex_pickup, ex_dropoff)) = active_orders_by_rider.get(id)
            && let Some(detour) = evaluate_batch_detour_for_phase_km(
                *loc,
                *ex_pickup,
                *ex_dropoff,
                *picked_up,
                new_pickup,
                new_dropoff,
                detour_limit_km,
            )
            && best_batch.is_none_or(|(best_det, _)| detour < best_det)
        {
            best_batch = Some((detour, *id));
        }
    }

    Ok(best_free.or(best_batch).map(|(_, id)| id))
}

async fn find_candidate_across_radii(
    db: &PgPool,
    redis: &ConnectionManager,
    surge: SurgeSnapshot,
    pickup: GeoPoint,
    dropoff: GeoPoint,
    rider_offline_ms: u64,
    excluded: &HashSet<Uuid>,
) -> Result<Option<Uuid>, AppError> {
    const GEO_COUNTS: &[usize] = &[50, 200, 500];
    for radius_km in surge.search_radii_km() {
        for &count in GEO_COUNTS {
            let (online, raw_len) = filter_online_geo_candidates(
                redis,
                pickup,
                *radius_km,
                count,
                rider_offline_ms,
                excluded,
            )
            .await?;
            if let Some(rider) =
                pick_best_candidate(db, &online, pickup, dropoff, surge.batch_detour_limit_km)
                    .await?
            {
                return Ok(Some(rider));
            }
            if raw_len < count {
                // Exhausted all riders inside this radius; widen radius ring next.
                break;
            }
        }
    }
    Ok(None)
}

/// Runs a single dispatch attempt for an unassigned `READY` order.
///
/// Returns `Ok(Some(offer_id))` if a new offer was created, or `Ok(None)` if the order is already
/// assigned/pending or no eligible online rider was found.
///
/// # Errors
///
/// Returns [`AppError`] on database or Redis failure.
#[allow(clippy::too_many_lines)]
pub async fn dispatch_order(
    db: &PgPool,
    redis: &ConnectionManager,
    offer_timeout_ms: u64,
    rider_offline_ms: u64,
    order_id: Uuid,
) -> Result<Option<Uuid>, AppError> {
    let order: Option<(String, Option<Uuid>, f64, f64, f64, f64)> = sqlx::query_as(
        "SELECT status, rider_id, pickup_lat, pickup_lng, dropoff_lat, dropoff_lng \
         FROM orders WHERE id = $1",
    )
    .bind(order_id)
    .fetch_optional(db)
    .await?;

    let Some((status, rider_id, p_lat, p_lng, d_lat, d_lng)) = order else {
        return Ok(None);
    };
    if status != "READY" || rider_id.is_some() {
        return Ok(None);
    }

    let offer_history: Vec<(Uuid, i32, bool)> = sqlx::query_as(
        "SELECT rider_id, attempt_number, (status = 'PENDING' AND expires_at > NOW()) AS is_fresh \
         FROM dispatch_offers WHERE order_id = $1",
    )
    .bind(order_id)
    .fetch_all(db)
    .await?;

    let mut excluded: HashSet<Uuid> = HashSet::with_capacity(offer_history.len());
    let mut max_attempt = 0_i32;
    for (prev_rider, attempt, is_fresh) in offer_history {
        if is_fresh {
            return Ok(None);
        }
        excluded.insert(prev_rider);
        if attempt > max_attempt {
            max_attempt = attempt;
        }
    }
    let attempt_number = max_attempt.saturating_add(1);

    let surge = compute_surge_snapshot(db).await?;
    let pickup = GeoPoint {
        lat: p_lat,
        lng: p_lng,
    };
    let dropoff = GeoPoint {
        lat: d_lat,
        lng: d_lng,
    };

    let mut chosen = find_candidate_across_radii(
        db,
        redis,
        surge,
        pickup,
        dropoff,
        rider_offline_ms,
        &excluded,
    )
    .await?;

    // If every nearby rider was already offered and expired/dropped, reset the exclusion set so
    // the order can be re-offered rather than stalling permanently in READY.
    if chosen.is_none() && !excluded.is_empty() {
        let empty = HashSet::new();
        chosen = find_candidate_across_radii(
            db,
            redis,
            surge,
            pickup,
            dropoff,
            rider_offline_ms,
            &empty,
        )
        .await?;
    }

    let Some(rider_id) = chosen else {
        tracing::trace!(order_id = %order_id, surge_active = surge.active, "no eligible online rider found for order");
        return Ok(None);
    };

    let timeout_ms_i64 = i64::try_from(offer_timeout_ms).unwrap_or(30_000);
    let inserted: Option<(Uuid, DateTime<Utc>)> = sqlx::query_as(
        "INSERT INTO dispatch_offers (order_id, rider_id, status, attempt_number, expires_at) \
         VALUES ($1, $2, 'PENDING', $3, NOW() + ($4 * interval '1 millisecond')) \
         ON CONFLICT (order_id) WHERE status = 'PENDING' DO NOTHING \
         RETURNING id, expires_at",
    )
    .bind(order_id)
    .bind(rider_id)
    .bind(attempt_number)
    .bind(timeout_ms_i64)
    .fetch_optional(db)
    .await?;

    let Some((offer_id, expires_at)) = inserted else {
        return Ok(None);
    };

    let mut conn = redis.clone();
    if let Err(err) = redis::cmd("ZADD")
        .arg(DISPATCH_TIMEOUTS_KEY)
        .arg(expires_at.timestamp_millis())
        .arg(offer_id.to_string())
        .query_async::<i64>(&mut conn)
        .await
    {
        tracing::warn!(offer_id = %offer_id, error = %err, "failed to schedule offer timeout in Redis ZSET");
    }

    tracing::info!(
        order_id = %order_id,
        offer_id = %offer_id,
        rider_id = %rider_id,
        attempt_number,
        surge_active = surge.active,
        "dispatch offer created"
    );

    Ok(Some(offer_id))
}

/// Expires due offers from both Redis ZSET (`dispatch:timeouts`) and PostgreSQL clock, then
/// re-enqueues affected orders onto `dispatch:stream`.
///
/// # Errors
///
/// Returns [`AppError`] on database or Redis failure.
pub async fn sweep_expired_offers(
    db: &PgPool,
    redis: &ConnectionManager,
) -> Result<usize, AppError> {
    static SCRIPT: std::sync::LazyLock<redis::Script> =
        std::sync::LazyLock::new(|| redis::Script::new(POP_EXPIRED_LUA));
    let mut conn = redis.clone();
    let popped: Vec<String> = SCRIPT
        .key(DISPATCH_TIMEOUTS_KEY)
        .arg(now_epoch_ms())
        .arg(100)
        .invoke_async(&mut conn)
        .await?;

    let mut expired_orders = Vec::new();
    for raw_id in popped {
        let Ok(offer_id) = Uuid::parse_str(&raw_id) else {
            continue;
        };
        if let Some(order_id) = sqlx::query_scalar::<_, Uuid>(
            "UPDATE dispatch_offers \
             SET status = 'EXPIRED', responded_at = NOW() \
             WHERE id = $1 AND status = 'PENDING' AND expires_at <= NOW() \
             RETURNING order_id",
        )
        .bind(offer_id)
        .fetch_optional(db)
        .await?
        {
            expired_orders.push(order_id);
        }
    }

    // Fallback DB clock sweep in case a Redis ZADD failed or restarted.
    let db_expired: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE dispatch_offers \
         SET status = 'EXPIRED', responded_at = NOW() \
         WHERE status = 'PENDING' AND expires_at <= NOW() \
         RETURNING order_id",
    )
    .fetch_all(db)
    .await?;
    expired_orders.extend(db_expired);

    let count = expired_orders.len();
    for order_id in expired_orders {
        tracing::info!(order_id = %order_id, "offer expired; re-enqueueing order for dispatch");
        let _ = crate::orders::enqueue_dispatch_stream(redis, order_id).await;
    }

    Ok(count)
}

/// Repairs Redis `rider:active_orders:{rider_id}` membership sets from authoritative PostgreSQL
/// active assignments so transient post-accept `SADD` failures self-heal automatically.
///
/// # Errors
///
/// Returns [`AppError`] on database or Redis failure.
pub async fn reconcile_active_rider_sets(
    db: &PgPool,
    redis: &ConnectionManager,
) -> Result<usize, AppError> {
    let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT rider_id, id \
         FROM orders \
         WHERE rider_id IS NOT NULL AND status IN ('READY', 'PICKED_UP') \
         LIMIT 500",
    )
    .fetch_all(db)
    .await?;

    if rows.is_empty() {
        return Ok(0);
    }

    let mut pipe = redis::pipe();
    for (rider_id, order_id) in &rows {
        pipe.cmd("SADD")
            .arg(format!("rider:active_orders:{rider_id}"))
            .arg(order_id.to_string())
            .ignore();
    }
    let mut conn = redis.clone();
    pipe.query_async::<()>(&mut conn).await?;
    Ok(rows.len())
}

/// Scans one fair keyset page of `READY` unassigned orders lacking an active `PENDING` offer and
/// dispatches them, advancing `cursor` so older un-dispatchable orders cannot starve newer ones.
///
/// # Errors
///
/// Returns [`AppError`] on database failure.
pub async fn reconcile_unassigned_orders_with_cursor(
    db: &PgPool,
    redis: &ConnectionManager,
    offer_timeout_ms: u64,
    rider_offline_ms: u64,
    cursor: &mut Option<(DateTime<Utc>, Uuid)>,
) -> Result<usize, AppError> {
    let rows: Vec<(Uuid, DateTime<Utc>)> = if let Some((last_ready, last_id)) = *cursor {
        sqlx::query_as(
            "SELECT o.id, COALESCE(o.ready_at, o.placed_at) AS sort_at \
             FROM orders o \
             WHERE o.status = 'READY' \
               AND o.rider_id IS NULL \
               AND (COALESCE(o.ready_at, o.placed_at), o.id) > ($1, $2) \
               AND NOT EXISTS ( \
                   SELECT 1 FROM dispatch_offers d \
                   WHERE d.order_id = o.id AND d.status = 'PENDING' AND d.expires_at > NOW() \
               ) \
             ORDER BY sort_at ASC, o.id ASC \
             LIMIT 50",
        )
        .bind(last_ready)
        .bind(last_id)
        .fetch_all(db)
        .await?
    } else {
        sqlx::query_as(
            "SELECT o.id, COALESCE(o.ready_at, o.placed_at) AS sort_at \
             FROM orders o \
             WHERE o.status = 'READY' \
               AND o.rider_id IS NULL \
               AND NOT EXISTS ( \
                   SELECT 1 FROM dispatch_offers d \
                   WHERE d.order_id = o.id AND d.status = 'PENDING' AND d.expires_at > NOW() \
               ) \
             ORDER BY sort_at ASC, o.id ASC \
             LIMIT 50",
        )
        .fetch_all(db)
        .await?
    };

    *cursor = if rows.len() == 50 {
        rows.last().map(|(id, ts)| (*ts, *id))
    } else {
        None
    };

    let mut dispatched = 0usize;
    for (order_id, _) in rows {
        if dispatch_order(db, redis, offer_timeout_ms, rider_offline_ms, order_id)
            .await?
            .is_some()
        {
            dispatched += 1;
        }
    }

    Ok(dispatched)
}

/// Scans for `READY` unassigned orders lacking an active `PENDING` offer and enqueues them.
///
/// # Errors
///
/// Returns [`AppError`] on database failure.
pub async fn reconcile_unassigned_orders(
    db: &PgPool,
    redis: &ConnectionManager,
    offer_timeout_ms: u64,
    rider_offline_ms: u64,
) -> Result<usize, AppError> {
    let mut cursor = None;
    reconcile_unassigned_orders_with_cursor(
        db,
        redis,
        offer_timeout_ms,
        rider_offline_ms,
        &mut cursor,
    )
    .await
}

async fn ensure_consumer_group(redis: &ConnectionManager) {
    let mut conn = redis.clone();
    let res: Result<String, redis::RedisError> = redis::cmd("XGROUP")
        .arg("CREATE")
        .arg(DISPATCH_STREAM_KEY)
        .arg(DISPATCH_GROUP)
        .arg("0")
        .arg("MKSTREAM")
        .query_async(&mut conn)
        .await;
    if let Err(err) = res
        && !err.to_string().contains("BUSYGROUP")
    {
        tracing::warn!(error = %err, "failed to create dispatch consumer group");
    }
}

/// Spawns the Redis Streams dispatch worker (`XREADGROUP`) on a dedicated Redis connection so
/// blocking reads never stall the shared `ConnectionManager`, dispatching each batch concurrently.
#[must_use]
pub fn spawn_dispatch_worker(
    db: PgPool,
    redis_url: String,
    redis: ConnectionManager,
    offer_timeout_ms: u64,
    rider_offline_ms: u64,
    shutdown: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let client = match redis::Client::open(redis_url.as_str()) {
            Ok(c) => c,
            Err(err) => {
                tracing::error!(error = %err, "invalid Redis URL for dispatch stream worker");
                return;
            },
        };

        ensure_consumer_group(&redis).await;
        let consumer = format!("worker-{}", Uuid::new_v4());
        let conn_cfg =
            redis::AsyncConnectionConfig::new().set_response_timeout(Some(Duration::from_secs(5)));
        let mut block_conn = match client
            .get_multiplexed_async_connection_with_config(&conn_cfg)
            .await
        {
            Ok(c) => c,
            Err(err) => {
                tracing::error!(error = %err, "failed to open dedicated Redis connection for dispatch worker");
                return;
            },
        };
        let mut ack_conn = redis.clone();

        loop {
            if shutdown.is_cancelled() {
                tracing::debug!("dispatch stream worker stopped");
                break;
            }

            let mut cmd = redis::cmd("XREADGROUP");
            cmd.arg("GROUP")
                .arg(DISPATCH_GROUP)
                .arg(&consumer)
                .arg("COUNT")
                .arg(4)
                .arg("BLOCK")
                .arg(500)
                .arg("STREAMS")
                .arg(DISPATCH_STREAM_KEY)
                .arg(">");
            let read_res: Result<redis::streams::StreamReadReply, redis::RedisError> = tokio::select! {
                () = shutdown.cancelled() => break,
                res = cmd.query_async(&mut block_conn) => res,
            };

            let reply = match read_res {
                Ok(r) => r,
                Err(err) => {
                    tracing::warn!(error = %err, "dispatch XREADGROUP failed; reconnecting");
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    if let Ok(c) = client
                        .get_multiplexed_async_connection_with_config(&conn_cfg)
                        .await
                    {
                        block_conn = c;
                    }
                    continue;
                },
            };

            // Process up to 4 unique orders concurrently per stream batch to avoid self-contention.
            let mut join_set = tokio::task::JoinSet::new();
            let mut seen_orders = HashSet::new();
            let mut entry_ids = Vec::new();
            for key in reply.keys {
                for entry in key.ids {
                    entry_ids.push(entry.id);
                    if let Some(raw_id) = entry
                        .map
                        .get("order_id")
                        .and_then(|v| redis::from_redis_value::<String>(v.clone()).ok())
                        && let Ok(order_id) = Uuid::parse_str(&raw_id)
                        && seen_orders.insert(order_id)
                    {
                        let db_c = db.clone();
                        let redis_c = redis.clone();
                        join_set.spawn(async move {
                            if let Err(err) = dispatch_order(
                                &db_c,
                                &redis_c,
                                offer_timeout_ms,
                                rider_offline_ms,
                                order_id,
                            )
                            .await
                            {
                                tracing::error!(order_id = %order_id, error = %err, "dispatch_order failed");
                            }
                        });
                    }
                }
            }
            while join_set.join_next().await.is_some() {}

            if !entry_ids.is_empty() {
                let mut xack = redis::cmd("XACK");
                xack.arg(DISPATCH_STREAM_KEY).arg(DISPATCH_GROUP);
                for eid in &entry_ids {
                    xack.arg(eid);
                }
                let _: Result<i64, redis::RedisError> = xack.query_async(&mut ack_conn).await;
            }
        }
    })
}

/// Spawns the 500ms offer-timeout sweeper task.
#[must_use]
pub fn spawn_timeout_sweeper(
    db: PgPool,
    redis: ConnectionManager,
    shutdown: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                () = shutdown.cancelled() => {
                    tracing::debug!("offer timeout sweeper stopped");
                    break;
                }
                _ = tick.tick() => {
                    if let Err(err) = sweep_expired_offers(&db, &redis).await {
                        tracing::warn!(error = %err, "offer timeout sweep failed");
                    }
                }
            }
        }
    })
}

/// Spawns the dispatch reconciliation sweeper waking immediately when a rider releases a slot
/// (via `dispatch_wake`) or every 5 seconds as a safety net.
#[must_use]
pub fn spawn_reconciler(
    db: PgPool,
    redis: ConnectionManager,
    offer_timeout_ms: u64,
    rider_offline_ms: u64,
    dispatch_wake: std::sync::Arc<tokio::sync::Notify>,
    shutdown: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut cursor = None;
        loop {
            tokio::select! {
                () = shutdown.cancelled() => {
                    tracing::debug!("dispatch reconciler stopped");
                    break;
                }
                () = dispatch_wake.notified() => {
                    if let Err(err) = reconcile_active_rider_sets(&db, &redis).await {
                        tracing::warn!(error = %err, "active rider set repair failed");
                    }
                    if let Err(err) = reconcile_unassigned_orders_with_cursor(
                        &db,
                        &redis,
                        offer_timeout_ms,
                        rider_offline_ms,
                        &mut cursor,
                    )
                    .await
                    {
                        tracing::warn!(error = %err, "dispatch wake reconcile failed");
                    }
                }
                _ = tick.tick() => {
                    if let Err(err) = reconcile_active_rider_sets(&db, &redis).await {
                        tracing::warn!(error = %err, "active rider set repair failed");
                    }
                    if let Err(err) = reconcile_unassigned_orders_with_cursor(
                        &db,
                        &redis,
                        offer_timeout_ms,
                        rider_offline_ms,
                        &mut cursor,
                    )
                    .await
                    {
                        tracing::warn!(error = %err, "dispatch reconciler failed");
                    }
                }
            }
        }
    })
}

/// Registers dispatch routes onto an [`OpenApiRouter`].
pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(get_surge))
        .routes(routes!(list_rider_offers))
        .routes(routes!(accept_offer))
}
