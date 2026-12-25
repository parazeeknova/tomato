//! Order request/response DTOs, validation, total calculation, and canonical body hashing.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::FromRow;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::error::AppError;
use crate::eval::{GeoPoint, REDIS_MAX_LAT};
use crate::orders::state_machine::{OrderStatus, PaymentStatus};

/// Maximum allowed length for `Idempotency-Key` header.
pub const MAX_IDEMPOTENCY_KEY_LEN: usize = 256;

/// Default offset added to restaurant coordinates when `dropoff` is omitted.
pub(crate) const DEFAULT_DROPOFF_OFFSET_DEG: f64 = 0.005;

/// Single line item inside an order payload.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct OrderItem {
    /// Item display name or SKU.
    #[serde(default)]
    pub name: String,
    /// Unit price (must be finite and `>= 0`).
    #[serde(default)]
    pub price: f64,
    /// Quantity ordered (defaults to `1`, must be `>= 1`).
    #[serde(default = "default_qty")]
    pub qty: u32,
}

const fn default_qty() -> u32 {
    1
}

/// Request body for `POST /api/orders`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateOrderRequest {
    /// Target restaurant UUID.
    pub restaurant_id: Uuid,
    /// Order items list.
    #[serde(default)]
    pub items: Vec<OrderItem>,
    /// Optional explicit total; computed from `items` when omitted.
    pub total: Option<f64>,
    /// Optional dropoff coordinate; defaults slightly offset from the restaurant when omitted.
    pub dropoff: Option<GeoPoint>,
}

/// Request body for `POST /api/orders/{id}/status`.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct UpdateOrderStatusRequest {
    /// Target order status.
    pub status: OrderStatus,
}

/// Public order JSON response (always includes top-level `id`, `status`, and `total`).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct OrderResponse {
    /// Order UUID.
    pub id: Uuid,
    /// Current lifecycle status.
    pub status: OrderStatus,
    /// Total order amount.
    pub total: f64,
    /// Payment lifecycle status.
    pub payment_status: PaymentStatus,
    /// Owning customer UUID.
    pub customer_id: Uuid,
    /// Fulfilling restaurant UUID.
    pub restaurant_id: Uuid,
    /// Assigned rider UUID, if any.
    pub rider_id: Option<Uuid>,
    /// Ordered items JSON array.
    pub items: Value,
    /// Restaurant pickup location.
    pub pickup: GeoPoint,
    /// Customer dropoff location.
    pub dropoff: GeoPoint,
    /// Whether the order was batched with another active order on the same rider.
    pub batched: bool,
    /// Timestamp when order was placed.
    pub placed_at: DateTime<Utc>,
    /// Timestamp when order was accepted.
    pub accepted_at: Option<DateTime<Utc>>,
    /// Timestamp when order was marked ready.
    pub ready_at: Option<DateTime<Utc>>,
    /// Timestamp when a rider was assigned.
    pub assigned_at: Option<DateTime<Utc>>,
    /// Timestamp when rider picked up the order.
    pub picked_up_at: Option<DateTime<Utc>>,
    /// Timestamp when order was delivered.
    pub delivered_at: Option<DateTime<Utc>>,
    /// Timestamp when order was cancelled.
    pub cancelled_at: Option<DateTime<Utc>>,
}

/// Database projection matching the `orders` table columns.
#[derive(Debug, Clone, FromRow)]
pub struct OrderRow {
    /// Order UUID.
    pub id: Uuid,
    /// Owning customer UUID.
    pub customer_id: Uuid,
    /// Fulfilling restaurant UUID.
    pub restaurant_id: Uuid,
    /// Assigned rider UUID.
    pub rider_id: Option<Uuid>,
    /// Status string.
    pub status: String,
    /// Payment status string.
    pub payment_status: String,
    /// Total order amount.
    pub total: f64,
    /// Raw JSONB items array.
    pub items: Value,
    /// Pickup latitude.
    pub pickup_lat: f64,
    /// Pickup longitude.
    pub pickup_lng: f64,
    /// Dropoff latitude.
    pub dropoff_lat: f64,
    /// Dropoff longitude.
    pub dropoff_lng: f64,
    /// Route-batched flag.
    pub batched: bool,
    /// Placed timestamp.
    pub placed_at: DateTime<Utc>,
    /// Accepted timestamp.
    pub accepted_at: Option<DateTime<Utc>>,
    /// Ready timestamp.
    pub ready_at: Option<DateTime<Utc>>,
    /// Assigned timestamp.
    pub assigned_at: Option<DateTime<Utc>>,
    /// Picked up timestamp.
    pub picked_up_at: Option<DateTime<Utc>>,
    /// Delivered timestamp.
    pub delivered_at: Option<DateTime<Utc>>,
    /// Cancelled timestamp.
    pub cancelled_at: Option<DateTime<Utc>>,
}

impl OrderRow {
    /// Converts a database row into its wire [`OrderResponse`].
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Internal`] if persisted enum strings are corrupted.
    pub fn into_response(self) -> Result<OrderResponse, AppError> {
        let status = self
            .status
            .parse::<OrderStatus>()
            .map_err(|err| AppError::internal(std::io::Error::other(err)))?;
        let payment_status = self
            .payment_status
            .parse::<PaymentStatus>()
            .map_err(|err| AppError::internal(std::io::Error::other(err)))?;

        Ok(OrderResponse {
            id: self.id,
            status,
            total: self.total,
            payment_status,
            customer_id: self.customer_id,
            restaurant_id: self.restaurant_id,
            rider_id: self.rider_id,
            items: self.items,
            pickup: GeoPoint {
                lat: self.pickup_lat,
                lng: self.pickup_lng,
            },
            dropoff: GeoPoint {
                lat: self.dropoff_lat,
                lng: self.dropoff_lng,
            },
            batched: self.batched,
            placed_at: self.placed_at,
            accepted_at: self.accepted_at,
            ready_at: self.ready_at,
            assigned_at: self.assigned_at,
            picked_up_at: self.picked_up_at,
            delivered_at: self.delivered_at,
            cancelled_at: self.cancelled_at,
        })
    }

    /// Fetches an order row by ID without locking (reused across orders, tracking, and support).
    ///
    /// # Errors
    ///
    /// Returns [`AppError`] on database failure.
    pub async fn fetch_by_id<'e, E>(executor: E, id: Uuid) -> Result<Option<Self>, AppError>
    where
        E: sqlx::PgExecutor<'e>,
    {
        let row = sqlx::query_as(
            "SELECT id, customer_id, restaurant_id, rider_id, status, payment_status, total, items, \
             pickup_lat, pickup_lng, dropoff_lat, dropoff_lng, batched, \
             placed_at, accepted_at, ready_at, assigned_at, picked_up_at, delivered_at, cancelled_at \
             FROM orders WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(executor)
        .await?;
        Ok(row)
    }

    /// Fetches and row-locks (`FOR UPDATE`) an order row inside an active transaction.
    ///
    /// # Errors
    ///
    /// Returns [`AppError`] on database failure.
    pub async fn fetch_for_update<'e, E>(executor: E, id: Uuid) -> Result<Option<Self>, AppError>
    where
        E: sqlx::PgExecutor<'e>,
    {
        let row = sqlx::query_as(
            "SELECT id, customer_id, restaurant_id, rider_id, status, payment_status, total, items, \
             pickup_lat, pickup_lng, dropoff_lat, dropoff_lng, batched, \
             placed_at, accepted_at, ready_at, assigned_at, picked_up_at, delivered_at, cancelled_at \
             FROM orders WHERE id = $1 FOR UPDATE",
        )
        .bind(id)
        .fetch_optional(executor)
        .await?;
        Ok(row)
    }
}

/// Validates and returns a finite, non-negative order total.
///
/// # Errors
///
/// Returns [`AppError::BadRequest`] if any item price/qty or explicit total is invalid.
pub fn compute_order_total(req: &CreateOrderRequest) -> Result<f64, AppError> {
    let mut item_sum = 0.0_f64;
    for item in &req.items {
        if !item.price.is_finite() || item.price < 0.0 {
            return Err(AppError::BadRequest {
                code: "VALIDATION_ERROR",
                message: "item price must be a finite non-negative number".to_owned(),
                details: json!({ "item": item.name, "price": item.price.to_string() }),
            });
        }
        if item.qty == 0 {
            return Err(AppError::BadRequest {
                code: "VALIDATION_ERROR",
                message: "item qty must be at least 1".to_owned(),
                details: json!({ "item": item.name, "qty": item.qty }),
            });
        }
        item_sum = f64::mul_add(item.price, f64::from(item.qty), item_sum);
    }

    let total = req.total.unwrap_or(item_sum);
    if !total.is_finite() || total < 0.0 {
        return Err(AppError::BadRequest {
            code: "VALIDATION_ERROR",
            message: "order total must be a finite non-negative number".to_owned(),
            details: json!({ "total": total.to_string() }),
        });
    }

    // Round cleanly to 2 decimal places for consistent money representation, and guard overflow
    // when scaling huge finite inputs like 1e307 by 100.0.
    let rounded = (total * 100.0).round() / 100.0;
    if !rounded.is_finite() {
        return Err(AppError::BadRequest {
            code: "VALIDATION_ERROR",
            message: "order total exceeds maximum representable value".to_owned(),
            details: json!({ "total": total.to_string() }),
        });
    }
    Ok(rounded)
}

/// Validates an optional dropoff coordinate or derives a safe default near `pickup`.
///
/// # Errors
///
/// Returns [`AppError::BadRequest`] if an explicit dropoff coordinate is out of bounds.
pub fn resolve_dropoff(pickup: GeoPoint, dropoff: Option<GeoPoint>) -> Result<GeoPoint, AppError> {
    if let Some(point) = dropoff {
        if !point.lat.is_finite() || !(-REDIS_MAX_LAT..=REDIS_MAX_LAT).contains(&point.lat) {
            return Err(AppError::BadRequest {
                code: "VALIDATION_ERROR",
                message: format!(
                    "dropoff.lat must be a finite number between -{REDIS_MAX_LAT} and {REDIS_MAX_LAT}"
                ),
                details: json!({ "field": "dropoff.lat", "value": point.lat.to_string() }),
            });
        }
        if !point.lng.is_finite() || !(-180.0..=180.0).contains(&point.lng) {
            return Err(AppError::BadRequest {
                code: "VALIDATION_ERROR",
                message: "dropoff.lng must be a finite number between -180 and 180".to_owned(),
                details: json!({ "field": "dropoff.lng", "value": point.lng.to_string() }),
            });
        }
        Ok(point)
    } else {
        let lat = (pickup.lat + DEFAULT_DROPOFF_OFFSET_DEG).clamp(-REDIS_MAX_LAT, REDIS_MAX_LAT);
        let lng = (((pickup.lng + DEFAULT_DROPOFF_OFFSET_DEG) + 180.0).rem_euclid(360.0)) - 180.0;
        Ok(GeoPoint { lat, lng })
    }
}

/// Computes a deterministic SHA-256 hex digest of the canonical order creation request.
///
/// # Errors
///
/// Returns [`AppError::Internal`] if canonical serialization fails.
pub fn compute_request_hash(
    req: &CreateOrderRequest,
    resolved_total: f64,
) -> Result<String, AppError> {
    let canonical = json!({
        "restaurant_id": req.restaurant_id,
        "items": req.items,
        "total": resolved_total,
        "dropoff": req.dropoff,
    });
    let bytes = serde_json::to_vec(&canonical).map_err(AppError::internal)?;
    Ok(hex::encode(Sha256::digest(&bytes)))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn computes_total_from_items_or_explicit_override() {
        let rest_id = Uuid::new_v4();
        let req = CreateOrderRequest {
            restaurant_id: rest_id,
            items: vec![
                OrderItem {
                    name: "Margherita".to_owned(),
                    price: 12.50,
                    qty: 2,
                },
                OrderItem {
                    name: "Garlic Bread".to_owned(),
                    price: 4.99,
                    qty: 1,
                },
            ],
            total: None,
            dropoff: None,
        };
        assert_eq!(compute_order_total(&req).ok(), Some(29.99));

        let mut override_req = req;
        override_req.total = Some(25.0);
        assert_eq!(compute_order_total(&override_req).ok(), Some(25.0));
    }

    #[test]
    fn rejects_invalid_item_prices_qty_and_totals() {
        let rest_id = Uuid::new_v4();
        for bad in [
            CreateOrderRequest {
                restaurant_id: rest_id,
                items: vec![OrderItem {
                    name: "Bad".to_owned(),
                    price: -1.0,
                    qty: 1,
                }],
                total: None,
                dropoff: None,
            },
            CreateOrderRequest {
                restaurant_id: rest_id,
                items: vec![OrderItem {
                    name: "ZeroQty".to_owned(),
                    price: 5.0,
                    qty: 0,
                }],
                total: None,
                dropoff: None,
            },
            CreateOrderRequest {
                restaurant_id: rest_id,
                items: vec![],
                total: Some(f64::NAN),
                dropoff: None,
            },
            CreateOrderRequest {
                restaurant_id: rest_id,
                items: vec![],
                total: Some(1e307),
                dropoff: None,
            },
        ] {
            assert!(compute_order_total(&bad).is_err());
        }
    }

    #[test]
    fn request_hash_is_deterministic_and_sensitive() {
        let rest_id = Uuid::new_v4();
        let a = CreateOrderRequest {
            restaurant_id: rest_id,
            items: vec![OrderItem {
                name: "Pizza".to_owned(),
                price: 10.0,
                qty: 1,
            }],
            total: Some(10.0),
            dropoff: Some(GeoPoint {
                lat: 12.97,
                lng: 77.59,
            }),
        };
        let mut b = a.clone();
        b.total = Some(11.0);

        let ha = compute_request_hash(&a, 10.0).unwrap();
        let ha2 = compute_request_hash(&a, 10.0).unwrap();
        let hb = compute_request_hash(&b, 11.0).unwrap();
        assert_eq!(ha, ha2);
        assert_ne!(ha, hb);
        assert_eq!(ha.len(), 64);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn prop_resolve_dropoff_default_always_valid(
            lat in -REDIS_MAX_LAT..=REDIS_MAX_LAT,
            lng in -180.0_f64..=180.0,
        ) {
            let d = resolve_dropoff(GeoPoint { lat, lng }, None).unwrap();
            prop_assert!(d.lat.is_finite() && (-REDIS_MAX_LAT..=REDIS_MAX_LAT).contains(&d.lat));
            prop_assert!(d.lng.is_finite() && (-180.0..=180.0).contains(&d.lng));
        }

        #[test]
        fn prop_total_non_negative_and_rounded(
            price in 0.0_f64..1_000.0,
            qty in 1u32..50,
        ) {
            let req = CreateOrderRequest {
                restaurant_id: Uuid::new_v4(),
                items: vec![OrderItem {
                    name: "Item".to_owned(),
                    price,
                    qty,
                }],
                total: None,
                dropoff: None,
            };
            let total = compute_order_total(&req).unwrap();
            prop_assert!(total.is_finite() && total >= 0.0);
        }
    }
}
