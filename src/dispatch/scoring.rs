//! Pure surge-aware radius selection and route-aware batching detour scoring.

use serde::Serialize;
use utoipa::ToSchema;

use crate::eval::GeoPoint;
use crate::locations::haversine_km;

/// Surge activation threshold (`unassigned_ready_orders / max(1, free_rider_slots)`).
pub const SURGE_THRESHOLD: f64 = 1.2;

/// Maximum pickup-to-pickup distance (km) to qualify for route batching.
pub const MAX_BATCH_PICKUP_KM: f64 = 1.5;

/// Maximum added route detour (km) under normal demand.
pub const NORMAL_BATCH_DETOUR_KM: f64 = 2.5;

/// Maximum added route detour (km) under surge demand.
pub const SURGE_BATCH_DETOUR_KM: f64 = 3.5;

/// Progressive search radii (km) under normal demand.
pub const NORMAL_RADII_KM: &[f64] = &[3.0, 6.0, 12.0, 25.0];

/// Progressive search radii (km) during surge (widened initial ring).
pub const SURGE_RADII_KM: &[f64] = &[5.0, 12.0, 25.0];

/// Snapshot of current city-wide surge state.
#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
pub struct SurgeSnapshot {
    /// Whether surge mode is currently active (`ratio > 1.2`).
    pub active: bool,
    /// `unassigned_ready_orders / max(1, free_rider_slots)`.
    pub ratio: f64,
    /// Count of `READY` orders without an assigned rider.
    pub unassigned_ready_orders: i64,
    /// Sum of free capacity slots across riders.
    pub free_rider_slots: i64,
    /// Starting search radius in kilometers.
    pub initial_radius_km: f64,
    /// Maximum allowed route detour (km) for batching.
    pub batch_detour_limit_km: f64,
}

impl SurgeSnapshot {
    /// Computes surge state from unassigned ready order count and free rider capacity slots.
    #[must_use]
    pub fn from_counts(unassigned_ready_orders: i64, free_rider_slots: i64) -> Self {
        #[allow(clippy::cast_precision_loss)]
        let ratio = (unassigned_ready_orders.max(0) as f64) / (free_rider_slots.max(1) as f64);
        let active = ratio > SURGE_THRESHOLD;
        Self {
            active,
            ratio,
            unassigned_ready_orders: unassigned_ready_orders.max(0),
            free_rider_slots: free_rider_slots.max(0),
            initial_radius_km: if active {
                SURGE_RADII_KM.first().copied().unwrap_or(5.0)
            } else {
                NORMAL_RADII_KM.first().copied().unwrap_or(3.0)
            },
            batch_detour_limit_km: if active {
                SURGE_BATCH_DETOUR_KM
            } else {
                NORMAL_BATCH_DETOUR_KM
            },
        }
    }

    /// Returns progressive search radius rings for the current surge state.
    #[must_use]
    pub const fn search_radii_km(self) -> &'static [f64] {
        if self.active {
            SURGE_RADII_KM
        } else {
            NORMAL_RADII_KM
        }
    }
}

/// Evaluates whether a new order can be batched onto a rider already holding one active order.
///
/// Accounts for whether the existing order is already `PICKED_UP` and checks all valid
/// pickup-before-dropoff stop orderings.
///
/// Returns `Some(detour_km)` when pickup separation is `<= 1.5 km` and the best stop-order detour
/// does not exceed `detour_limit_km`, otherwise `None`.
#[must_use]
pub fn evaluate_batch_detour_for_phase_km(
    rider_loc: GeoPoint,
    existing_pickup: GeoPoint,
    existing_dropoff: GeoPoint,
    existing_picked_up: bool,
    new_pickup: GeoPoint,
    new_dropoff: GeoPoint,
    detour_limit_km: f64,
) -> Option<f64> {
    let pickup_gap_km = haversine_km(existing_pickup, new_pickup);
    if pickup_gap_km > MAX_BATCH_PICKUP_KM {
        return None;
    }

    let (base_route, best_route) = if existing_picked_up {
        // Existing pickup leg is already completed; only the remaining dropoff is in the baseline.
        let base = haversine_km(rider_loc, existing_dropoff);
        let r1 = haversine_km(rider_loc, new_pickup)
            + haversine_km(new_pickup, new_dropoff)
            + haversine_km(new_dropoff, existing_dropoff);
        let r2 = haversine_km(rider_loc, new_pickup)
            + haversine_km(new_pickup, existing_dropoff)
            + haversine_km(existing_dropoff, new_dropoff);
        let r3 = haversine_km(rider_loc, existing_dropoff)
            + haversine_km(existing_dropoff, new_pickup)
            + haversine_km(new_pickup, new_dropoff);
        (base, r1.min(r2).min(r3))
    } else {
        let base = haversine_km(rider_loc, existing_pickup)
            + haversine_km(existing_pickup, existing_dropoff);
        // Evaluate all valid stop orderings where each pickup precedes its own dropoff.
        let r_ex_new_ex_new = haversine_km(rider_loc, existing_pickup)
            + pickup_gap_km
            + haversine_km(new_pickup, existing_dropoff)
            + haversine_km(existing_dropoff, new_dropoff);
        let r_ex_new_new_ex = haversine_km(rider_loc, existing_pickup)
            + pickup_gap_km
            + haversine_km(new_pickup, new_dropoff)
            + haversine_km(new_dropoff, existing_dropoff);
        let r_new_ex_ex_new = haversine_km(rider_loc, new_pickup)
            + pickup_gap_km
            + haversine_km(existing_pickup, existing_dropoff)
            + haversine_km(existing_dropoff, new_dropoff);
        let r_new_ex_new_ex = haversine_km(rider_loc, new_pickup)
            + pickup_gap_km
            + haversine_km(existing_pickup, new_dropoff)
            + haversine_km(new_dropoff, existing_dropoff);
        let best = r_ex_new_ex_new
            .min(r_ex_new_new_ex)
            .min(r_new_ex_ex_new)
            .min(r_new_ex_new_ex);
        (base, best)
    };

    let detour_km = (best_route - base_route).max(0.0);
    (detour_km <= detour_limit_km).then_some(detour_km)
}

/// Evaluates whether a new order can be batched onto a rider already holding one `READY` order.
#[must_use]
pub fn evaluate_batch_detour_km(
    rider_loc: GeoPoint,
    existing_pickup: GeoPoint,
    existing_dropoff: GeoPoint,
    new_pickup: GeoPoint,
    new_dropoff: GeoPoint,
    detour_limit_km: f64,
) -> Option<f64> {
    evaluate_batch_detour_for_phase_km(
        rider_loc,
        existing_pickup,
        existing_dropoff,
        false,
        new_pickup,
        new_dropoff,
        detour_limit_km,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surge_activates_above_threshold() {
        let normal = SurgeSnapshot::from_counts(12, 10);
        assert!(!normal.active);
        assert!((normal.initial_radius_km - 3.0).abs() < f64::EPSILON);
        assert!((normal.batch_detour_limit_km - NORMAL_BATCH_DETOUR_KM).abs() < f64::EPSILON);

        let surge = SurgeSnapshot::from_counts(13, 10);
        assert!(surge.active);
        assert!((surge.initial_radius_km - 5.0).abs() < f64::EPSILON);
        assert!((surge.batch_detour_limit_km - SURGE_BATCH_DETOUR_KM).abs() < f64::EPSILON);

        let zero_slots = SurgeSnapshot::from_counts(2, 0);
        assert!(zero_slots.active);
        assert!((zero_slots.ratio - 2.0).abs() < f64::EPSILON);
    }

    #[test]
    fn batch_scoring_accepts_nearby_route_and_rejects_far_pickup_or_detour() {
        let rider = GeoPoint {
            lat: 12.970,
            lng: 77.590,
        };
        let p1 = GeoPoint {
            lat: 12.972,
            lng: 77.592,
        };
        let d1 = GeoPoint {
            lat: 12.990,
            lng: 77.610,
        };
        // Very close pickup & dropoff along the same direction.
        let p2_close = GeoPoint {
            lat: 12.973,
            lng: 77.593,
        };
        let d2_close = GeoPoint {
            lat: 12.992,
            lng: 77.612,
        };
        assert!(
            evaluate_batch_detour_km(rider, p1, d1, p2_close, d2_close, NORMAL_BATCH_DETOUR_KM)
                .is_some()
        );

        // Far pickup (> 1.5 km).
        let p2_far = GeoPoint {
            lat: 13.000,
            lng: 77.620,
        };
        assert!(
            evaluate_batch_detour_km(rider, p1, d1, p2_far, d2_close, SURGE_BATCH_DETOUR_KM)
                .is_none()
        );

        // Close pickup, huge opposite-direction dropoff detour.
        let d2_opposite = GeoPoint {
            lat: 12.900,
            lng: 77.520,
        };
        assert!(
            evaluate_batch_detour_km(rider, p1, d1, p2_close, d2_opposite, NORMAL_BATCH_DETOUR_KM)
                .is_none()
        );
    }
}
