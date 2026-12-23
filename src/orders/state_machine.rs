//! Pure Rust order state machine validator matching `docs/architecture.md`.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::json;
use utoipa::ToSchema;

use crate::auth::Role;
use crate::error::AppError;

/// Lifecycle statuses persisted in `orders.status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum OrderStatus {
    /// Created by customer; awaiting payment.
    Placed,
    /// Payment confirmed; accepted by restaurant.
    Accepted,
    /// Prepared by restaurant; eligible for rider dispatch.
    Ready,
    /// Picked up by assigned rider; in transit to dropoff.
    PickedUp,
    /// Terminal: delivered to customer.
    Delivered,
    /// Terminal: cancelled before pickup.
    Cancelled,
}

impl OrderStatus {
    /// Returns the canonical `SCREAMING_SNAKE_CASE` database/wire string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Placed => "PLACED",
            Self::Accepted => "ACCEPTED",
            Self::Ready => "READY",
            Self::PickedUp => "PICKED_UP",
            Self::Delivered => "DELIVERED",
            Self::Cancelled => "CANCELLED",
        }
    }

    /// Returns `true` for terminal statuses (`DELIVERED`, `CANCELLED`).
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Delivered | Self::Cancelled)
    }
}

impl fmt::Display for OrderStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for OrderStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "PLACED" => Ok(Self::Placed),
            "ACCEPTED" => Ok(Self::Accepted),
            "READY" => Ok(Self::Ready),
            "PICKED_UP" => Ok(Self::PickedUp),
            "DELIVERED" => Ok(Self::Delivered),
            "CANCELLED" => Ok(Self::Cancelled),
            other => Err(format!("invalid order status '{other}'")),
        }
    }
}

/// Payment statuses persisted in `orders.payment_status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PaymentStatus {
    /// Awaiting payment confirmation webhook.
    Pending,
    /// Confirmed via `payment.succeeded`.
    Paid,
    /// Failed payment attempt.
    Failed,
}

impl PaymentStatus {
    /// Returns the canonical `SCREAMING_SNAKE_CASE` database/wire string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "PENDING",
            Self::Paid => "PAID",
            Self::Failed => "FAILED",
        }
    }
}

impl fmt::Display for PaymentStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PaymentStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "PENDING" => Ok(Self::Pending),
            "PAID" => Ok(Self::Paid),
            "FAILED" => Ok(Self::Failed),
            other => Err(format!("invalid payment status '{other}'")),
        }
    }
}

/// Pure result of validating an order status transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionOutcome {
    /// Transition is valid and should mutate the database.
    Apply {
        /// Enqueue `order_id` onto Redis `dispatch:stream` after commit.
        enqueue_dispatch: bool,
        /// Decrement assigned rider's `active_order_count` and remove from Redis active set.
        release_rider: bool,
        /// Cancel any `PENDING` dispatch offers for this order.
        cancel_pending_offers: bool,
    },
    /// Request matches current state (idempotent no-op for `ACCEPTED` when already `PAID`).
    NoOpIdempotent,
}

/// Validates a transition from `current` to `target` for `actor_role`.
///
/// # Errors
///
/// Returns:
/// - `403 FORBIDDEN` if `actor_role` is not allowed to perform this transition.
/// - `409 PAYMENT_REQUIRED` if attempting `PLACED -> ACCEPTED` before `payment_status == PAID`.
/// - `409 INVALID_STATE_TRANSITION` for terminal states, illegal jumps, or missing rider on pickup.
pub fn validate_transition(
    current: OrderStatus,
    target: OrderStatus,
    payment_status: PaymentStatus,
    actor_role: Role,
    has_assigned_rider: bool,
) -> Result<TransitionOutcome, AppError> {
    if current == OrderStatus::Accepted
        && target == OrderStatus::Accepted
        && payment_status == PaymentStatus::Paid
        && matches!(actor_role, Role::Restaurant | Role::Admin)
    {
        return Ok(TransitionOutcome::NoOpIdempotent);
    }

    if current.is_terminal() {
        return Err(invalid_transition(current, target));
    }

    match (current, target) {
        (OrderStatus::Placed, OrderStatus::Accepted) => {
            require_transition_role(
                actor_role,
                &[Role::Restaurant, Role::Admin],
                current,
                target,
            )?;
            if payment_status != PaymentStatus::Paid {
                return Err(AppError::Conflict {
                    code: "PAYMENT_REQUIRED",
                    message: "Order cannot be accepted before payment is confirmed".to_owned(),
                    details: json!({
                        "payment_status": payment_status.as_str(),
                        "from": current.as_str(),
                        "to": target.as_str(),
                    }),
                });
            }
            Ok(TransitionOutcome::Apply {
                enqueue_dispatch: false,
                release_rider: false,
                cancel_pending_offers: false,
            })
        },
        (OrderStatus::Accepted, OrderStatus::Ready) => {
            require_transition_role(
                actor_role,
                &[Role::Restaurant, Role::Admin],
                current,
                target,
            )?;
            Ok(TransitionOutcome::Apply {
                enqueue_dispatch: true,
                release_rider: false,
                cancel_pending_offers: false,
            })
        },
        (OrderStatus::Ready, OrderStatus::PickedUp) => {
            require_transition_role(actor_role, &[Role::Rider, Role::Admin], current, target)?;
            if !has_assigned_rider {
                return Err(AppError::Conflict {
                    code: "INVALID_STATE_TRANSITION",
                    message: "Cannot mark order PICKED_UP before a rider is assigned".to_owned(),
                    details: json!({
                        "from": current.as_str(),
                        "to": target.as_str(),
                        "reason": "NO_ASSIGNED_RIDER",
                    }),
                });
            }
            Ok(TransitionOutcome::Apply {
                enqueue_dispatch: false,
                release_rider: false,
                cancel_pending_offers: false,
            })
        },
        (OrderStatus::PickedUp, OrderStatus::Delivered) => {
            require_transition_role(actor_role, &[Role::Rider, Role::Admin], current, target)?;
            Ok(TransitionOutcome::Apply {
                enqueue_dispatch: false,
                release_rider: has_assigned_rider,
                cancel_pending_offers: false,
            })
        },
        (
            OrderStatus::Placed | OrderStatus::Accepted | OrderStatus::Ready,
            OrderStatus::Cancelled,
        ) => {
            require_transition_role(
                actor_role,
                &[Role::Customer, Role::Restaurant, Role::Admin],
                current,
                target,
            )?;
            let is_ready = current == OrderStatus::Ready;
            Ok(TransitionOutcome::Apply {
                enqueue_dispatch: false,
                release_rider: is_ready && has_assigned_rider,
                cancel_pending_offers: is_ready,
            })
        },
        _ => Err(invalid_transition(current, target)),
    }
}

fn require_transition_role(
    actor_role: Role,
    allowed: &[Role],
    from: OrderStatus,
    to: OrderStatus,
) -> Result<(), AppError> {
    if allowed.contains(&actor_role) {
        Ok(())
    } else {
        Err(AppError::forbidden(format!(
            "Role '{actor_role}' cannot transition order from {from} to {to}"
        )))
    }
}

fn invalid_transition(from: OrderStatus, to: OrderStatus) -> AppError {
    AppError::Conflict {
        code: "INVALID_STATE_TRANSITION",
        message: format!("Cannot transition order from {from} to {to}"),
        details: json!({
            "from": from.as_str(),
            "to": to.as_str(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use rstest::rstest;

    use super::*;

    const ALL_STATUSES: [OrderStatus; 6] = [
        OrderStatus::Placed,
        OrderStatus::Accepted,
        OrderStatus::Ready,
        OrderStatus::PickedUp,
        OrderStatus::Delivered,
        OrderStatus::Cancelled,
    ];
    const ALL_PAYMENTS: [PaymentStatus; 3] = [
        PaymentStatus::Pending,
        PaymentStatus::Paid,
        PaymentStatus::Failed,
    ];
    const ALL_ROLES: [Role; 4] = [Role::Customer, Role::Restaurant, Role::Rider, Role::Admin];

    #[rstest]
    // Legal transitions
    #[case(
        OrderStatus::Placed,
        OrderStatus::Accepted,
        PaymentStatus::Paid,
        Role::Restaurant,
        false,
        true
    )]
    #[case(
        OrderStatus::Placed,
        OrderStatus::Accepted,
        PaymentStatus::Paid,
        Role::Admin,
        false,
        true
    )]
    #[case(
        OrderStatus::Accepted,
        OrderStatus::Accepted,
        PaymentStatus::Paid,
        Role::Restaurant,
        false,
        true
    )]
    #[case(
        OrderStatus::Accepted,
        OrderStatus::Ready,
        PaymentStatus::Paid,
        Role::Restaurant,
        false,
        true
    )]
    #[case(
        OrderStatus::Ready,
        OrderStatus::PickedUp,
        PaymentStatus::Paid,
        Role::Rider,
        true,
        true
    )]
    #[case(
        OrderStatus::PickedUp,
        OrderStatus::Delivered,
        PaymentStatus::Paid,
        Role::Rider,
        true,
        true
    )]
    #[case(
        OrderStatus::Placed,
        OrderStatus::Cancelled,
        PaymentStatus::Pending,
        Role::Customer,
        false,
        true
    )]
    #[case(
        OrderStatus::Accepted,
        OrderStatus::Cancelled,
        PaymentStatus::Paid,
        Role::Restaurant,
        false,
        true
    )]
    #[case(
        OrderStatus::Ready,
        OrderStatus::Cancelled,
        PaymentStatus::Paid,
        Role::Customer,
        true,
        true
    )]
    // Guard / role / illegal transitions
    #[case(
        OrderStatus::Placed,
        OrderStatus::Accepted,
        PaymentStatus::Pending,
        Role::Restaurant,
        false,
        false
    )]
    #[case(
        OrderStatus::Placed,
        OrderStatus::Accepted,
        PaymentStatus::Failed,
        Role::Admin,
        false,
        false
    )]
    #[case(
        OrderStatus::Placed,
        OrderStatus::Accepted,
        PaymentStatus::Paid,
        Role::Customer,
        false,
        false
    )]
    #[case(
        OrderStatus::Accepted,
        OrderStatus::Ready,
        PaymentStatus::Paid,
        Role::Customer,
        false,
        false
    )]
    #[case(
        OrderStatus::Accepted,
        OrderStatus::Ready,
        PaymentStatus::Paid,
        Role::Rider,
        false,
        false
    )]
    #[case(
        OrderStatus::Ready,
        OrderStatus::PickedUp,
        PaymentStatus::Paid,
        Role::Rider,
        false,
        false
    )]
    #[case(
        OrderStatus::Ready,
        OrderStatus::PickedUp,
        PaymentStatus::Paid,
        Role::Restaurant,
        true,
        false
    )]
    #[case(
        OrderStatus::PickedUp,
        OrderStatus::Cancelled,
        PaymentStatus::Paid,
        Role::Admin,
        true,
        false
    )]
    #[case(
        OrderStatus::PickedUp,
        OrderStatus::Delivered,
        PaymentStatus::Paid,
        Role::Customer,
        true,
        false
    )]
    #[case(
        OrderStatus::Delivered,
        OrderStatus::Cancelled,
        PaymentStatus::Paid,
        Role::Admin,
        true,
        false
    )]
    #[case(
        OrderStatus::Cancelled,
        OrderStatus::Accepted,
        PaymentStatus::Paid,
        Role::Admin,
        false,
        false
    )]
    #[case(
        OrderStatus::Placed,
        OrderStatus::Ready,
        PaymentStatus::Paid,
        Role::Admin,
        false,
        false
    )]
    #[case(
        OrderStatus::Placed,
        OrderStatus::Delivered,
        PaymentStatus::Paid,
        Role::Admin,
        true,
        false
    )]
    fn transition_matrix_cases(
        #[case] from: OrderStatus,
        #[case] to: OrderStatus,
        #[case] pay: PaymentStatus,
        #[case] role: Role,
        #[case] has_rider: bool,
        #[case] expected_ok: bool,
    ) {
        let res = validate_transition(from, to, pay, role, has_rider);
        assert_eq!(
            res.is_ok(),
            expected_ok,
            "case ({from}->{to}, {pay}, {role}, rider={has_rider}): {res:?}"
        );
    }

    #[test]
    fn side_effect_flags_match_spec() {
        assert_eq!(
            validate_transition(
                OrderStatus::Accepted,
                OrderStatus::Ready,
                PaymentStatus::Paid,
                Role::Restaurant,
                false
            )
            .ok(),
            Some(TransitionOutcome::Apply {
                enqueue_dispatch: true,
                release_rider: false,
                cancel_pending_offers: false,
            })
        );

        assert_eq!(
            validate_transition(
                OrderStatus::Ready,
                OrderStatus::Cancelled,
                PaymentStatus::Paid,
                Role::Customer,
                true
            )
            .ok(),
            Some(TransitionOutcome::Apply {
                enqueue_dispatch: false,
                release_rider: true,
                cancel_pending_offers: true,
            })
        );

        assert_eq!(
            validate_transition(
                OrderStatus::PickedUp,
                OrderStatus::Delivered,
                PaymentStatus::Paid,
                Role::Rider,
                true
            )
            .ok(),
            Some(TransitionOutcome::Apply {
                enqueue_dispatch: false,
                release_rider: true,
                cancel_pending_offers: false,
            })
        );

        assert_eq!(
            validate_transition(
                OrderStatus::Accepted,
                OrderStatus::Accepted,
                PaymentStatus::Paid,
                Role::Restaurant,
                false
            )
            .ok(),
            Some(TransitionOutcome::NoOpIdempotent)
        );
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn prop_terminal_states_never_exit(
            term_idx in 0usize..2,
            target_idx in 0usize..6,
            pay_idx in 0usize..3,
            role_idx in 0usize..4,
            has_rider in any::<bool>(),
        ) {
            let from = if term_idx == 0 { OrderStatus::Delivered } else { OrderStatus::Cancelled };
            let res = validate_transition(
                from,
                ALL_STATUSES[target_idx],
                ALL_PAYMENTS[pay_idx],
                ALL_ROLES[role_idx],
                has_rider,
            );
            prop_assert!(res.is_err());
        }
    }
}
