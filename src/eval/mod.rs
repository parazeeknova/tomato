//! Evaluation actor seeding hook (`POST /api/eval/actors`, gated by `ENABLE_EVAL_HOOKS`).

use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::json;
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Role, issue_token};
use crate::error::AppError;

/// Default rider capacity when omitted from `POST /api/eval/actors`.
pub const DEFAULT_RIDER_CAPACITY: i32 = 2;

/// Maximum rider capacity allowed in eval seeding.
pub const MAX_RIDER_CAPACITY: i32 = 20;

/// Maximum actors of each type created in a single eval request.
pub const MAX_ACTORS_PER_TYPE: usize = 500;

/// Minimum jitter radius around `near` in meters.
const JITTER_MIN_M: f64 = 50.0;

/// Maximum jitter radius around `near` in meters.
const JITTER_MAX_M: f64 = 400.0;

/// Maximum latitude supported by Redis `GEOADD` (Web Mercator EPSG:3857 limit).
pub const REDIS_MAX_LAT: f64 = 85.051_128_78;

/// Approximate meters per degree of latitude.
const METERS_PER_DEG_LAT: f64 = 111_320.0;

/// Default initial speed stored in `rider:meta:{id}` (km/h).
const DEFAULT_SPEED_KMH: f64 = 22.0;

/// Geographic coordinate pair.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct GeoPoint {
    /// Latitude in degrees (`-90..=90`).
    pub lat: f64,
    /// Longitude in degrees (`-180..=180`).
    pub lng: f64,
}

/// Request body for `POST /api/eval/actors` (non-negotiable contract in `AGENTS.md`).
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct SeedActorsRequest {
    /// Number of riders to create and seed into Redis GEO + heartbeat.
    #[serde(default)]
    pub riders: usize,
    /// Number of restaurants to create around `near`.
    #[serde(default)]
    pub restaurants: usize,
    /// Number of customers to create.
    #[serde(default)]
    pub customers: usize,
    /// Center coordinate for jittered restaurants and riders.
    pub near: GeoPoint,
    /// Optional rider capacity override (defaults to `2`).
    pub rider_capacity: Option<i32>,
}

/// Seeded rider entry returned by `POST /api/eval/actors`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SeededRider {
    /// Rider UUID (`users.id` / `riders.id`).
    pub id: Uuid,
    /// Signed HS256 JWT for this rider.
    pub token: String,
    /// Rider's maximum concurrent active orders.
    pub capacity: i32,
}

/// Seeded restaurant or customer entry returned by `POST /api/eval/actors`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SeededActor {
    /// Actor UUID (`users.id`).
    pub id: Uuid,
    /// Signed HS256 JWT for this actor.
    pub token: String,
}

/// Response body for `POST /api/eval/actors` (exact contract shape from `AGENTS.md`).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SeedActorsResponse {
    /// Seeded riders (already online in Redis GEO + heartbeat).
    pub riders: Vec<SeededRider>,
    /// Seeded restaurants.
    pub restaurants: Vec<SeededActor>,
    /// Seeded customers.
    pub customers: Vec<SeededActor>,
}

/// Validates a [`SeedActorsRequest`] and returns the effective rider capacity.
///
/// # Errors
///
/// Returns [`AppError::BadRequest`] with `VALIDATION_ERROR` for invalid coordinates, counts, or
/// capacity.
pub fn validate_request(req: &SeedActorsRequest) -> Result<i32, AppError> {
    if !req.near.lat.is_finite() || !(-REDIS_MAX_LAT..=REDIS_MAX_LAT).contains(&req.near.lat) {
        return Err(AppError::BadRequest {
            code: "VALIDATION_ERROR",
            message: format!(
                "near.lat must be a finite number between -{REDIS_MAX_LAT} and {REDIS_MAX_LAT}"
            ),
            details: json!({ "field": "near.lat", "value": req.near.lat.to_string() }),
        });
    }

    if !req.near.lng.is_finite() || !(-180.0..=180.0).contains(&req.near.lng) {
        return Err(AppError::BadRequest {
            code: "VALIDATION_ERROR",
            message: "near.lng must be a finite number between -180 and 180".to_owned(),
            details: json!({ "field": "near.lng", "value": req.near.lng.to_string() }),
        });
    }

    let capacity = req.rider_capacity.unwrap_or(DEFAULT_RIDER_CAPACITY);
    if !(1..=MAX_RIDER_CAPACITY).contains(&capacity) {
        return Err(AppError::BadRequest {
            code: "VALIDATION_ERROR",
            message: format!("rider_capacity must be between 1 and {MAX_RIDER_CAPACITY}"),
            details: json!({ "field": "rider_capacity", "value": capacity }),
        });
    }

    for (field, count) in [
        ("riders", req.riders),
        ("restaurants", req.restaurants),
        ("customers", req.customers),
    ] {
        if count > MAX_ACTORS_PER_TYPE {
            return Err(AppError::BadRequest {
                code: "VALIDATION_ERROR",
                message: format!("{field} count cannot exceed {MAX_ACTORS_PER_TYPE}"),
                details: json!({ "field": field, "value": count }),
            });
        }
    }

    Ok(capacity)
}

/// Applies a polar offset `(distance_m, bearing_rad)` around `center`.
///
/// Reflects outward latitude steps inward near `±REDIS_MAX_LAT` so the requested displacement
/// is preserved while staying strictly inside Redis `GEOADD` and PostgreSQL `CHECK` bounds.
/// Wraps longitude into `[-180, 180]` across the antimeridian.
#[must_use]
pub fn jitter_coordinate(center: GeoPoint, distance_m: f64, bearing_rad: f64) -> GeoPoint {
    let raw_delta_lat = (distance_m * bearing_rad.cos()) / METERS_PER_DEG_LAT;
    let candidate_lat = center.lat + raw_delta_lat;
    let lat = if (-REDIS_MAX_LAT..=REDIS_MAX_LAT).contains(&candidate_lat) {
        candidate_lat
    } else {
        (center.lat - raw_delta_lat).clamp(-REDIS_MAX_LAT, REDIS_MAX_LAT)
    };

    // Guard cos(lat) near ±90° to prevent division by zero / Inf / NaN.
    let cos_lat = center.lat.to_radians().cos().abs().max(1e-6);
    let delta_lng = (distance_m * bearing_rad.sin()) / (METERS_PER_DEG_LAT * cos_lat);
    let raw_lng = center.lng + delta_lng;

    // Wrap strictly into [-180, 180].
    let wrapped_lng = ((raw_lng + 180.0).rem_euclid(360.0)) - 180.0;
    let lng = if wrapped_lng.is_finite() {
        wrapped_lng.clamp(-180.0, 180.0)
    } else {
        0.0
    };

    GeoPoint { lat, lng }
}

fn random_jitter(center: GeoPoint) -> GeoPoint {
    let distance_m = rand::random_range(JITTER_MIN_M..=JITTER_MAX_M);
    let bearing_rad = rand::random_range(0.0..std::f64::consts::TAU);
    jitter_coordinate(center, distance_m, bearing_rad)
}

fn now_epoch_ms() -> i64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    i64::try_from(millis).unwrap_or(i64::MAX)
}

async fn seed_riders_redis(
    redis: &redis::aio::ConnectionManager,
    entries: &[(Uuid, GeoPoint)],
) -> Result<(), AppError> {
    if entries.is_empty() {
        return Ok(());
    }

    // Seed all riders online into Redis in a single pipelined round-trip.
    // Note: GEOADD requires LONGITUDE FIRST, LATITUDE SECOND.
    let now_ms = now_epoch_ms();
    let mut pipe = redis::pipe();
    for (id, loc) in entries {
        let member = id.to_string();
        let meta_key = format!("rider:meta:{member}");
        pipe.cmd("GEOADD")
            .arg("riders:geo")
            .arg(loc.lng)
            .arg(loc.lat)
            .arg(&member)
            .ignore();
        pipe.cmd("ZADD")
            .arg("riders:heartbeat")
            .arg(now_ms)
            .arg(&member)
            .ignore();
        pipe.cmd("HSET")
            .arg(meta_key)
            .arg("lat")
            .arg(loc.lat)
            .arg("lng")
            .arg(loc.lng)
            .arg("speed_kmh")
            .arg(DEFAULT_SPEED_KMH)
            .arg("heading")
            .arg(0.0_f64)
            .arg("updated_at")
            .arg(now_ms)
            .ignore();
    }

    let mut conn = redis.clone();
    pipe.query_async::<()>(&mut conn).await?;
    Ok(())
}

async fn compensate_failed_seed(
    db: &sqlx::PgPool,
    redis: &redis::aio::ConnectionManager,
    user_ids: &[Uuid],
    rider_ids: &[Uuid],
) {
    if !rider_ids.is_empty() {
        let mut pipe = redis::pipe();
        for id in rider_ids {
            let member = id.to_string();
            pipe.cmd("ZREM").arg("riders:geo").arg(&member).ignore();
            pipe.cmd("ZREM")
                .arg("riders:heartbeat")
                .arg(&member)
                .ignore();
            pipe.cmd("DEL").arg(format!("rider:meta:{member}")).ignore();
        }
        let mut conn = redis.clone();
        if let Err(err) = pipe.query_async::<()>(&mut conn).await {
            tracing::warn!(error = %err, "failed to clean up partial Redis keys after eval seed error");
        }
    }

    if !user_ids.is_empty()
        && let Err(err) = sqlx::query("DELETE FROM users WHERE id = ANY($1)")
            .bind(user_ids)
            .execute(db)
            .await
    {
        tracing::error!(error = %err, "failed to roll back committed eval actors after Redis error");
    }
}

/// Seeds riders, restaurants, and customers with JWTs near `{lat, lng}`.
///
/// Returns `404 NOT_FOUND` unless `ENABLE_EVAL_HOOKS=true`.
#[utoipa::path(
    post,
    path = "/api/eval/actors",
    tag = "eval",
    request_body = SeedActorsRequest,
    responses(
        (status = 200, description = "Seeded actors with JWTs", body = SeedActorsResponse),
        (status = 400, description = "Invalid request payload", body = crate::error::ErrorEnvelope),
        (status = 404, description = "Eval hooks disabled", body = crate::error::ErrorEnvelope)
    )
)]
async fn seed_actors(
    State(state): State<AppState>,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<SeedActorsResponse>), AppError> {
    // Gate on the feature flag BEFORE parsing the JSON body so disabled hooks always return 404.
    if !state.config.enable_eval_hooks {
        return Err(AppError::not_found("Eval hooks are disabled"));
    }

    let req: SeedActorsRequest = serde_json::from_slice(&body)
        .map_err(|err| AppError::bad_request("INVALID_PAYLOAD", format!("Invalid JSON: {err}")))?;

    let capacity = validate_request(&req)?;
    let jwt_secret = &state.config.jwt_secret;

    let mut tx = state.db.begin().await?;
    let mut restaurants = Vec::with_capacity(req.restaurants);
    let mut riders = Vec::with_capacity(req.riders);
    let mut rider_geo_entries = Vec::with_capacity(req.riders);
    let mut customers = Vec::with_capacity(req.customers);

    for idx in 0..req.restaurants {
        let id = Uuid::new_v4();
        let loc = random_jitter(req.near);
        sqlx::query("INSERT INTO users (id, role, name) VALUES ($1, $2, $3)")
            .bind(id)
            .bind(Role::Restaurant.as_str())
            .bind(format!("Eval Restaurant {}", idx + 1))
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO restaurants (id, lat, lng) VALUES ($1, $2, $3)")
            .bind(id)
            .bind(loc.lat)
            .bind(loc.lng)
            .execute(&mut *tx)
            .await?;
        restaurants.push(SeededActor {
            id,
            token: issue_token(id, Role::Restaurant, jwt_secret)?,
        });
    }

    for idx in 0..req.riders {
        let id = Uuid::new_v4();
        let loc = random_jitter(req.near);
        sqlx::query("INSERT INTO users (id, role, name) VALUES ($1, $2, $3)")
            .bind(id)
            .bind(Role::Rider.as_str())
            .bind(format!("Eval Rider {}", idx + 1))
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO riders (id, capacity, active_order_count) VALUES ($1, $2, 0)")
            .bind(id)
            .bind(capacity)
            .execute(&mut *tx)
            .await?;
        riders.push(SeededRider {
            id,
            token: issue_token(id, Role::Rider, jwt_secret)?,
            capacity,
        });
        rider_geo_entries.push((id, loc));
    }

    for idx in 0..req.customers {
        let id = Uuid::new_v4();
        sqlx::query("INSERT INTO users (id, role, name) VALUES ($1, $2, $3)")
            .bind(id)
            .bind(Role::Customer.as_str())
            .bind(format!("Eval Customer {}", idx + 1))
            .execute(&mut *tx)
            .await?;
        customers.push(SeededActor {
            id,
            token: issue_token(id, Role::Customer, jwt_secret)?,
        });
    }

    tx.commit().await?;
    if let Err(err) = seed_riders_redis(&state.redis, &rider_geo_entries).await {
        let user_ids: Vec<Uuid> = restaurants
            .iter()
            .map(|r| r.id)
            .chain(riders.iter().map(|r| r.id))
            .chain(customers.iter().map(|c| c.id))
            .collect();
        let rider_ids: Vec<Uuid> = riders.iter().map(|r| r.id).collect();
        compensate_failed_seed(&state.db, &state.redis, &user_ids, &rider_ids).await;
        return Err(err);
    }

    Ok((
        StatusCode::OK,
        Json(SeedActorsResponse {
            riders,
            restaurants,
            customers,
        }),
    ))
}

/// Registers eval hook routes onto an [`OpenApiRouter`].
pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new().routes(routes!(seed_actors))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use rstest::rstest;

    use super::*;

    fn req_with(lat: f64, lng: f64, cap: Option<i32>) -> SeedActorsRequest {
        SeedActorsRequest {
            riders: 2,
            restaurants: 1,
            customers: 1,
            near: GeoPoint { lat, lng },
            rider_capacity: cap,
        }
    }

    #[rstest]
    #[case(12.9716, 77.5946, None, Ok(2))]
    #[case(0.0, 0.0, Some(1), Ok(1))]
    #[case(-85.051_128_78, -180.0, Some(20), Ok(20))]
    #[case(85.051_128_78, 180.0, Some(5), Ok(5))]
    #[case(85.1, 0.0, None, Err(()))]
    #[case(-85.1, 0.0, None, Err(()))]
    #[case(90.0, 0.0, None, Err(()))]
    #[case(-90.0, 0.0, None, Err(()))]
    #[case(0.0, 180.001, None, Err(()))]
    #[case(0.0, -180.001, None, Err(()))]
    #[case(f64::NAN, 0.0, None, Err(()))]
    #[case(0.0, f64::INFINITY, None, Err(()))]
    #[case(12.0, 77.0, Some(0), Err(()))]
    #[case(12.0, 77.0, Some(-1), Err(()))]
    #[case(12.0, 77.0, Some(21), Err(()))]
    fn validates_request_bounds(
        #[case] lat: f64,
        #[case] lng: f64,
        #[case] cap: Option<i32>,
        #[case] expected: Result<i32, ()>,
    ) {
        let actual = validate_request(&req_with(lat, lng, cap)).map_err(|_| ());
        assert_eq!(actual, expected);
    }

    #[test]
    fn rejects_excessive_actor_counts() {
        let req = SeedActorsRequest {
            riders: MAX_ACTORS_PER_TYPE + 1,
            restaurants: 0,
            customers: 0,
            near: GeoPoint {
                lat: 12.97,
                lng: 77.59,
            },
            rider_capacity: None,
        };
        assert!(matches!(
            validate_request(&req),
            Err(AppError::BadRequest {
                code: "VALIDATION_ERROR",
                ..
            })
        ));
    }

    #[test]
    fn jitter_reflects_inward_at_latitude_limits_preserving_displacement() {
        for (lat, bearing_rad) in [
            (REDIS_MAX_LAT, 0.0_f64),
            (-REDIS_MAX_LAT, std::f64::consts::PI),
        ] {
            let center = GeoPoint { lat, lng: 0.0 };
            let moved = jitter_coordinate(center, 100.0, bearing_rad);
            assert!((-REDIS_MAX_LAT..=REDIS_MAX_LAT).contains(&moved.lat));
            let moved_m = (moved.lat - center.lat).abs() * METERS_PER_DEG_LAT;
            assert!(
                (moved_m - 100.0).abs() < 1e-3,
                "expected ~100m inward displacement at lat {lat}, got {moved_m}m"
            );
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        #[test]
        fn prop_jitter_always_finite_and_in_pg_redis_bounds(
            lat in -90.0_f64..=90.0,
            lng in -180.0_f64..=180.0,
            dist in JITTER_MIN_M..=JITTER_MAX_M,
            bearing in 0.0_f64..std::f64::consts::TAU,
        ) {
            let p = jitter_coordinate(GeoPoint { lat, lng }, dist, bearing);
            prop_assert!(p.lat.is_finite() && (-REDIS_MAX_LAT..=REDIS_MAX_LAT).contains(&p.lat));
            prop_assert!(p.lng.is_finite() && (-180.0..=180.0).contains(&p.lng));
        }

        #[test]
        fn prop_jitter_at_antimeridian_wraps_cleanly(
            lat in -85.0_f64..=85.0,
            dist in JITTER_MIN_M..=JITTER_MAX_M,
            bearing in 0.0_f64..std::f64::consts::TAU,
        ) {
            let east = jitter_coordinate(GeoPoint { lat, lng: 179.9999 }, dist, bearing);
            let west = jitter_coordinate(GeoPoint { lat, lng: -179.9999 }, dist, bearing);
            prop_assert!((-180.0..=180.0).contains(&east.lng));
            prop_assert!((-180.0..=180.0).contains(&west.lng));
        }
    }
}
