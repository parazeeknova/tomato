//! Rider GPS location pipeline (Redis GEO + heartbeat + metadata), ETA math, and offline sweeper.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use chrono::Utc;
use redis::aio::ConnectionManager;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use uuid::Uuid;

use crate::AppState;
use crate::auth::AuthUser;
use crate::error::{AppError, AppJson, AppPath};
use crate::eval::{GeoPoint, REDIS_MAX_LAT};
use crate::orders::state_machine::OrderStatus;

/// Earth mean radius in kilometers.
const EARTH_RADIUS_KM: f64 = 6_371.0;

/// Urban road detour factor applied to straight-line Haversine distance.
pub const ROAD_DETOUR_FACTOR: f64 = 1.35;

/// Default rider speed (km/h) when no reliable EMA speed is available.
pub const DEFAULT_SPEED_KMH: f64 = 22.0;

/// Minimum clamped speed (km/h) for ETA calculations.
pub const MIN_SPEED_KMH: f64 = 12.0;

/// Maximum clamped speed (km/h) for ETA calculations.
pub const MAX_SPEED_KMH: f64 = 40.0;

/// Exponential moving average weight for newly observed speed samples.
const EMA_ALPHA: f64 = 0.35;

/// Default kitchen preparation estimate (seconds) for `PLACED`/`ACCEPTED` orders.
pub const PREP_ESTIMATE_SECS: i64 = 900;

/// Pickup handoff buffer (seconds) when a rider is assigned to a `READY` order.
pub const PICKUP_BUFFER_SECS: i64 = 120;

/// Minimum ETA (seconds) when a `PICKED_UP` order is still > 50m from dropoff.
const MIN_TRANSIT_ETA_SECS: i64 = 30;

/// Redis GEO key storing online riders.
pub const RIDERS_GEO_KEY: &str = "riders:geo";

/// Redis ZSET key storing rider heartbeat epoch milliseconds.
pub const RIDERS_HEARTBEAT_KEY: &str = "riders:heartbeat";

/// Request payload for `POST /api/riders/{id}/location`.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct UpdateLocationRequest {
    /// Rider latitude (`-85.05112878..=85.05112878`).
    pub lat: f64,
    /// Rider longitude (`-180.0..=180.0`).
    pub lng: f64,
    /// Optional instantaneous speed in km/h.
    pub speed_kmh: Option<f64>,
    /// Optional heading in degrees (`0..=360`).
    pub heading: Option<f64>,
}

/// Response payload for `POST /api/riders/{id}/location`.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct UpdateLocationResponse {
    /// Rider UUID.
    pub rider_id: Uuid,
    /// Recorded latitude.
    pub lat: f64,
    /// Recorded longitude.
    pub lng: f64,
    /// Updated EMA speed (km/h).
    pub speed_kmh: f64,
    /// Updated heading (degrees).
    pub heading: f64,
    /// Number of active orders notified via Redis Pub/Sub.
    pub active_orders_notified: usize,
    /// Heartbeat epoch timestamp in milliseconds.
    pub updated_at_ms: i64,
}

/// Returns current Unix timestamp in milliseconds.
#[must_use]
pub fn now_epoch_ms() -> i64 {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    i64::try_from(ms).unwrap_or(i64::MAX)
}

/// Computes great-circle Haversine distance in kilometers between two points.
#[must_use]
pub fn haversine_km(a: GeoPoint, b: GeoPoint) -> f64 {
    let d_lat = (b.lat - a.lat).to_radians();
    let d_lng = (b.lng - a.lng).to_radians();
    let lat1 = a.lat.to_radians();
    let lat2 = b.lat.to_radians();

    let sin_lat = (d_lat / 2.0).sin();
    let sin_lng = (d_lng / 2.0).sin();
    let h = sin_lng
        .mul_add(sin_lng * lat1.cos() * lat2.cos(), sin_lat * sin_lat)
        .clamp(0.0, 1.0);
    2.0 * EARTH_RADIUS_KM * h.sqrt().atan2((1.0 - h).sqrt())
}

/// Computes estimated urban road distance in kilometers (`1.35 * haversine`).
#[must_use]
pub fn road_distance_km(a: GeoPoint, b: GeoPoint) -> f64 {
    haversine_km(a, b) * ROAD_DETOUR_FACTOR
}

/// Clamps rider speed into the realistic urban range `[12, 40]` km/h.
#[must_use]
pub const fn clamp_speed_kmh(speed: f64) -> f64 {
    if speed.is_finite() {
        speed.clamp(MIN_SPEED_KMH, MAX_SPEED_KMH)
    } else {
        DEFAULT_SPEED_KMH
    }
}

fn travel_seconds(distance_km: f64, speed_kmh: f64) -> i64 {
    let speed = clamp_speed_kmh(speed_kmh);
    let secs = (distance_km / speed) * 3_600.0;
    if !secs.is_finite() || secs <= 0.0 {
        return 0;
    }
    #[allow(clippy::cast_possible_truncation)]
    let rounded = secs.round() as i64;
    rounded.max(0)
}

/// Computes updated EMA speed from an explicit speed reading or consecutive GPS pings.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn compute_ema_speed_kmh(
    prev_speed: Option<f64>,
    prev_point: Option<GeoPoint>,
    prev_ms: Option<i64>,
    next_point: GeoPoint,
    now_ms: i64,
    explicit_speed: Option<f64>,
) -> f64 {
    let base = prev_speed
        .filter(|s| s.is_finite() && *s > 0.0)
        .unwrap_or(DEFAULT_SPEED_KMH);

    let observed = explicit_speed
        .filter(|v| v.is_finite() && *v >= 0.0)
        .or_else(|| {
            let (prev, t0) = (prev_point?, prev_ms?);
            let dt_ms = now_ms.saturating_sub(t0);
            if dt_ms < 500 {
                return None;
            }
            #[allow(clippy::cast_precision_loss)]
            let dt_hours = (dt_ms as f64) / 3_600_000.0;
            let raw_speed = road_distance_km(prev, next_point) / dt_hours;
            (raw_speed.is_finite() && raw_speed > 0.1 && raw_speed <= 120.0).then_some(raw_speed)
        });

    let blended = observed.map_or(base, |sample| {
        EMA_ALPHA.mul_add(sample, (1.0 - EMA_ALPHA) * base)
    });
    clamp_speed_kmh(blended)
}

/// Computes phase-aware ETA in seconds matching `docs/architecture.md §6`.
#[must_use]
pub fn compute_phase_eta_seconds(
    status: OrderStatus,
    pickup: GeoPoint,
    dropoff: GeoPoint,
    rider_loc: Option<GeoPoint>,
    speed_kmh: f64,
) -> Option<i64> {
    match status {
        OrderStatus::Placed | OrderStatus::Accepted => {
            let leg = road_distance_km(pickup, dropoff);
            Some(PREP_ESTIMATE_SECS + travel_seconds(leg, DEFAULT_SPEED_KMH))
        },
        OrderStatus::Ready => {
            let leg_delivery = road_distance_km(pickup, dropoff);
            rider_loc.map_or_else(
                || Some(PICKUP_BUFFER_SECS + travel_seconds(leg_delivery, DEFAULT_SPEED_KMH)),
                |loc| {
                    let leg_pickup = road_distance_km(loc, pickup);
                    Some(
                        travel_seconds(leg_pickup, speed_kmh)
                            + PICKUP_BUFFER_SECS
                            + travel_seconds(leg_delivery, speed_kmh),
                    )
                },
            )
        },
        OrderStatus::PickedUp => {
            let loc = rider_loc?;
            let straight_km = haversine_km(loc, dropoff);
            let secs = travel_seconds(straight_km * ROAD_DETOUR_FACTOR, speed_kmh);
            if straight_km > 0.05 {
                Some(secs.max(MIN_TRANSIT_ETA_SECS))
            } else {
                Some(secs)
            }
        },
        OrderStatus::Delivered => Some(0),
        OrderStatus::Cancelled => None,
    }
}

/// Validates a rider location update payload.
///
/// # Errors
///
/// Returns [`AppError::BadRequest`] for out-of-bounds coordinates, speed, or heading.
pub fn validate_location(req: &UpdateLocationRequest) -> Result<(), AppError> {
    if !req.lat.is_finite() || !(-REDIS_MAX_LAT..=REDIS_MAX_LAT).contains(&req.lat) {
        return Err(AppError::BadRequest {
            code: "VALIDATION_ERROR",
            message: format!(
                "lat must be a finite number between -{REDIS_MAX_LAT} and {REDIS_MAX_LAT}"
            ),
            details: json!({ "field": "lat", "value": req.lat.to_string() }),
        });
    }
    if !req.lng.is_finite() || !(-180.0..=180.0).contains(&req.lng) {
        return Err(AppError::BadRequest {
            code: "VALIDATION_ERROR",
            message: "lng must be a finite number between -180 and 180".to_owned(),
            details: json!({ "field": "lng", "value": req.lng.to_string() }),
        });
    }
    if let Some(speed) = req.speed_kmh
        && (!speed.is_finite() || !(0.0..=160.0).contains(&speed))
    {
        return Err(AppError::BadRequest {
            code: "VALIDATION_ERROR",
            message: "speed_kmh must be finite and between 0 and 160".to_owned(),
            details: json!({ "field": "speed_kmh", "value": speed.to_string() }),
        });
    }
    if let Some(heading) = req.heading
        && (!heading.is_finite() || !(0.0..=360.0).contains(&heading))
    {
        return Err(AppError::BadRequest {
            code: "VALIDATION_ERROR",
            message: "heading must be finite and between 0 and 360".to_owned(),
            details: json!({ "field": "heading", "value": heading.to_string() }),
        });
    }
    Ok(())
}

/// Reads cached rider metadata (`lat`, `lng`, `speed_kmh`, `heading`, `updated_at`) from Redis.
pub async fn read_rider_meta(
    redis: &ConnectionManager,
    rider_id: Uuid,
) -> Option<(GeoPoint, f64, f64, i64)> {
    let key = format!("rider:meta:{rider_id}");
    let mut conn = redis.clone();
    let map: HashMap<String, String> = redis::cmd("HGETALL")
        .arg(&key)
        .query_async(&mut conn)
        .await
        .ok()?;
    if map.is_empty() {
        return None;
    }
    let lat = map.get("lat")?.parse::<f64>().ok()?;
    let lng = map.get("lng")?.parse::<f64>().ok()?;
    let speed = map
        .get("speed_kmh")
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(DEFAULT_SPEED_KMH);
    let heading = map
        .get("heading")
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(0.0);
    let updated_at = map
        .get("updated_at")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);
    Some((GeoPoint { lat, lng }, speed, heading, updated_at))
}

async fn notify_active_orders(
    state: &AppState,
    rider_id: Uuid,
    loc: GeoPoint,
    speed_kmh: f64,
    heading: f64,
) -> usize {
    let active_key = format!("rider:active_orders:{rider_id}");
    let mut conn = state.redis.clone();
    let members: Vec<String> = match redis::cmd("SMEMBERS")
        .arg(&active_key)
        .query_async(&mut conn)
        .await
    {
        Ok(m) => m,
        Err(err) => {
            tracing::warn!(rider_id = %rider_id, error = %err, "failed to read rider active orders set");
            return 0;
        },
    };

    if members.is_empty() {
        return 0;
    }

    let order_ids: Vec<Uuid> = members
        .iter()
        .filter_map(|s| Uuid::parse_str(s).ok())
        .collect();
    if order_ids.is_empty() {
        return 0;
    }

    let rows: Vec<(Uuid, String, String, f64, f64, f64, f64)> = match sqlx::query_as(
        "SELECT id, status, payment_status, pickup_lat, pickup_lng, dropoff_lat, dropoff_lng \
         FROM orders WHERE id = ANY($1)",
    )
    .bind(&order_ids)
    .fetch_all(&state.db)
    .await
    {
        Ok(r) => r,
        Err(err) => {
            tracing::warn!(rider_id = %rider_id, error = %err, "failed to load active order coordinates for ETA");
            return 0;
        },
    };

    let mut pipe = redis::pipe();
    let mut notified = 0usize;
    let now = Utc::now();
    for (order_id, status_str, payment_status, p_lat, p_lng, d_lat, d_lng) in rows {
        let Ok(status) = status_str.parse::<OrderStatus>() else {
            continue;
        };
        let eta_seconds = compute_phase_eta_seconds(
            status,
            GeoPoint {
                lat: p_lat,
                lng: p_lng,
            },
            GeoPoint {
                lat: d_lat,
                lng: d_lng,
            },
            Some(loc),
            speed_kmh,
        );
        let payload = json!({
            "event_type": "LOCATION_UPDATE",
            "order_id": order_id,
            "status": status,
            "payment_status": payment_status,
            "rider_id": rider_id,
            "rider_location": { "lat": loc.lat, "lng": loc.lng },
            "speed_kmh": speed_kmh,
            "heading": heading,
            "eta_seconds": eta_seconds,
            "timestamp": now,
        });
        pipe.cmd("PUBLISH")
            .arg(format!("order:track:{order_id}"))
            .arg(payload.to_string())
            .ignore();
        notified += 1;
    }

    if notified > 0
        && let Err(err) = pipe.query_async::<()>(&mut conn).await
    {
        tracing::warn!(rider_id = %rider_id, error = %err, "failed to publish location tracking events");
        return 0;
    }

    notified
}

/// Updates a rider's live location and heartbeat in Redis (never touches PostgreSQL for pings)
/// and broadcasts updated ETAs for every active order assigned to the rider.
#[utoipa::path(
    post,
    path = "/api/riders/{id}/location",
    tag = "locations",
    params(("id" = Uuid, Path, description = "Rider UUID")),
    request_body = UpdateLocationRequest,
    responses(
        (status = 200, description = "Location updated", body = UpdateLocationResponse),
        (status = 400, description = "Invalid coordinates or payload", body = crate::error::ErrorEnvelope),
        (status = 401, description = "Unauthorized", body = crate::error::ErrorEnvelope),
        (status = 403, description = "Forbidden", body = crate::error::ErrorEnvelope)
    )
)]
async fn update_location(
    State(state): State<AppState>,
    user: AuthUser,
    AppPath(rider_id): AppPath<Uuid>,
    AppJson(req): AppJson<UpdateLocationRequest>,
) -> Result<(StatusCode, Json<UpdateLocationResponse>), AppError> {
    user.require_roles(&[crate::auth::Role::Rider, crate::auth::Role::Admin])?;
    user.require_self_or_admin(rider_id)?;
    validate_location(&req)?;

    let now_ms = now_epoch_ms();
    let next_point = GeoPoint {
        lat: req.lat,
        lng: req.lng,
    };

    let prev = read_rider_meta(&state.redis, rider_id).await;
    let speed_kmh = compute_ema_speed_kmh(
        prev.map(|(_, s, ..)| s),
        prev.map(|(p, ..)| p),
        prev.map(|(_, _, _, t)| t),
        next_point,
        now_ms,
        req.speed_kmh,
    );
    let heading = req
        .heading
        .unwrap_or_else(|| prev.map_or(0.0, |(_, _, h, _)| h));

    // Single Redis pipeline round-trip. GEOADD requires LONGITUDE FIRST, LATITUDE SECOND.
    let member = rider_id.to_string();
    let meta_key = format!("rider:meta:{member}");
    let mut pipe = redis::pipe();
    pipe.cmd("GEOADD")
        .arg(RIDERS_GEO_KEY)
        .arg(req.lng)
        .arg(req.lat)
        .arg(&member)
        .ignore();
    pipe.cmd("ZADD")
        .arg(RIDERS_HEARTBEAT_KEY)
        .arg(now_ms)
        .arg(&member)
        .ignore();
    pipe.cmd("HSET")
        .arg(&meta_key)
        .arg("lat")
        .arg(req.lat)
        .arg("lng")
        .arg(req.lng)
        .arg("speed_kmh")
        .arg(speed_kmh)
        .arg("heading")
        .arg(heading)
        .arg("updated_at")
        .arg(now_ms)
        .ignore();
    pipe.cmd("EXPIRE").arg(&meta_key).arg(86_400).ignore();

    let mut conn = state.redis.clone();
    pipe.query_async::<()>(&mut conn).await?;

    let active_orders_notified =
        notify_active_orders(&state, rider_id, next_point, speed_kmh, heading).await;

    Ok((
        StatusCode::OK,
        Json(UpdateLocationResponse {
            rider_id,
            lat: req.lat,
            lng: req.lng,
            speed_kmh,
            heading,
            active_orders_notified,
            updated_at_ms: now_ms,
        }),
    ))
}

/// Atomically removes a rider from heartbeat and GEO sets only if their current heartbeat score is
/// still `<= cutoff_ms` (preventing races with fresh pings arriving mid-sweep).
const SWEEP_STALE_RIDER_LUA: &str = r"
local hb_key = KEYS[1]
local geo_key = KEYS[2]
local cutoff = tonumber(ARGV[1])
local removed = 0
for i = 2, #ARGV do
    local member = ARGV[i]
    local score = redis.call('ZSCORE', hb_key, member)
    if score and tonumber(score) <= cutoff then
        redis.call('ZREM', geo_key, member)
        redis.call('ZREM', hb_key, member)
        removed = removed + 1
    end
end
return removed
";

/// Removes riders whose heartbeat is older than `rider_offline_ms` from both `riders:geo` and
/// `riders:heartbeat` atomically.
///
/// # Errors
///
/// Returns [`AppError`] on Redis failure.
pub async fn sweep_offline_riders(
    redis: &ConnectionManager,
    rider_offline_ms: u64,
) -> Result<usize, AppError> {
    static SCRIPT: std::sync::LazyLock<redis::Script> =
        std::sync::LazyLock::new(|| redis::Script::new(SWEEP_STALE_RIDER_LUA));

    let cutoff_ms =
        now_epoch_ms().saturating_sub(i64::try_from(rider_offline_ms).unwrap_or(i64::MAX));
    let mut conn = redis.clone();
    let stale: Vec<String> = redis::cmd("ZRANGEBYSCORE")
        .arg(RIDERS_HEARTBEAT_KEY)
        .arg("-inf")
        .arg(cutoff_ms)
        .arg("LIMIT")
        .arg(0)
        .arg(500)
        .query_async(&mut conn)
        .await?;

    if stale.is_empty() {
        return Ok(0);
    }

    let mut invocation = SCRIPT.prepare_invoke();
    invocation
        .key(RIDERS_HEARTBEAT_KEY)
        .key(RIDERS_GEO_KEY)
        .arg(cutoff_ms);
    for member in &stale {
        invocation.arg(member);
    }
    let removed: usize = invocation.invoke_async(&mut conn).await?;

    if removed > 0 {
        tracing::info!(swept = removed, "swept offline riders from Redis GEO");
    }
    Ok(removed)
}

/// Spawns the supervised offline-rider sweeper running every 5 seconds.
#[must_use]
pub fn spawn_offline_sweeper(
    redis: ConnectionManager,
    rider_offline_ms: u64,
    shutdown: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                () = shutdown.cancelled() => {
                    tracing::debug!("offline rider sweeper stopped");
                    break;
                }
                _ = tick.tick() => {
                    if let Err(err) = sweep_offline_riders(&redis, rider_offline_ms).await {
                        tracing::warn!(error = %err, "offline rider sweep failed");
                    }
                }
            }
        }
    })
}

/// Registers location routes onto an [`OpenApiRouter`].
pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new().routes(routes!(update_location))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use rstest::rstest;

    use super::*;

    #[test]
    fn haversine_and_road_distance_properties() {
        let a = GeoPoint {
            lat: 12.9716,
            lng: 77.5946,
        };
        let b = GeoPoint {
            lat: 12.9816,
            lng: 77.6046,
        };
        assert!(haversine_km(a, a) < 1e-9);
        let d = haversine_km(a, b);
        assert!(d > 1.4 && d < 1.7, "expected ~1.55 km, got {d}");
        assert!(d.mul_add(-ROAD_DETOUR_FACTOR, road_distance_km(a, b)).abs() < 1e-9);
    }

    #[test]
    fn ema_speed_uses_explicit_and_clamps_bounds() {
        let p = GeoPoint {
            lat: 12.97,
            lng: 77.59,
        };
        let faster = compute_ema_speed_kmh(Some(20.0), Some(p), Some(0), p, 5_000, Some(100.0));
        assert!(faster > 20.0 && faster <= MAX_SPEED_KMH);

        let slower = compute_ema_speed_kmh(Some(14.0), Some(p), Some(0), p, 5_000, Some(0.0));
        assert!((MIN_SPEED_KMH..=14.0).contains(&slower));
    }

    #[rstest]
    #[case(OrderStatus::Delivered, Some(0))]
    #[case(OrderStatus::Cancelled, None)]
    fn phase_eta_handles_terminal_states(
        #[case] status: OrderStatus,
        #[case] expected: Option<i64>,
    ) {
        let p = GeoPoint {
            lat: 12.97,
            lng: 77.59,
        };
        assert_eq!(
            compute_phase_eta_seconds(status, p, p, Some(p), 22.0),
            expected
        );
    }

    #[test]
    fn phase_eta_decreases_as_rider_approaches_dropoff() {
        let pickup = GeoPoint {
            lat: 12.97,
            lng: 77.59,
        };
        let dropoff = GeoPoint {
            lat: 13.00,
            lng: 77.62,
        };
        let far = GeoPoint {
            lat: 12.97,
            lng: 77.59,
        };
        let near = GeoPoint {
            lat: 12.995,
            lng: 77.615,
        };
        let eta_far =
            compute_phase_eta_seconds(OrderStatus::PickedUp, pickup, dropoff, Some(far), 24.0)
                .unwrap();
        let eta_near =
            compute_phase_eta_seconds(OrderStatus::PickedUp, pickup, dropoff, Some(near), 24.0)
                .unwrap();
        assert!(eta_far > eta_near);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn prop_haversine_symmetric_and_non_negative(
            lat1 in -85.0_f64..=85.0,
            lng1 in -180.0_f64..=180.0,
            lat2 in -85.0_f64..=85.0,
            lng2 in -180.0_f64..=180.0,
        ) {
            let a = GeoPoint { lat: lat1, lng: lng1 };
            let b = GeoPoint { lat: lat2, lng: lng2 };
            let ab = haversine_km(a, b);
            let ba = haversine_km(b, a);
            prop_assert!(ab.is_finite() && ab >= 0.0);
            prop_assert!((ab - ba).abs() < 1e-6);
        }

        #[test]
        fn prop_clamped_speed_always_in_bounds(s in -1000.0_f64..=1000.0) {
            let c = clamp_speed_kmh(s);
            prop_assert!((MIN_SPEED_KMH..=MAX_SPEED_KMH).contains(&c));
        }
    }
}
