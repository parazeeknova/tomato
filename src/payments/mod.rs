//! Raw-body HMAC-SHA256 payment webhook verification and deduplication.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use uuid::Uuid;

use crate::AppState;
use crate::error::AppError;
use crate::orders::models::OrderRow;
use crate::orders::publish_tracking_event;

/// Signature header name mandated by `AGENTS.md`.
pub const SIGNATURE_HEADER: &str = "x-signature";

/// Maximum allowed clock skew / replay window in seconds (`±300s`).
pub const MAX_SIGNATURE_AGE_SECS: i64 = 300;

/// Webhook event payload (`POST /api/payments/webhook`).
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct PaymentWebhookEvent {
    /// Unique provider event ID used for idempotent deduplication.
    pub id: String,
    /// Event type (e.g. `"payment.succeeded"` or `"payment.failed"`).
    #[serde(rename = "type")]
    pub event_type: String,
    /// Event data object.
    pub data: PaymentEventData,
}

/// Inner `data` payload of [`PaymentWebhookEvent`].
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct PaymentEventData {
    /// Target order UUID.
    pub order_id: Uuid,
    /// Payment amount (must be finite and non-negative).
    pub amount: f64,
}

/// Response body returned by `POST /api/payments/webhook`.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct WebhookResponse {
    /// Processing outcome (`"processed"`, `"duplicate"`, or `"ignored"`).
    pub status: &'static str,
    /// Provider event ID.
    pub event_id: String,
    /// Order UUID when mutated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<Uuid>,
    /// Updated order status when mutated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_status: Option<String>,
}

/// Parsed `X-Signature: t=<unix_sec>,v1=<hex>` components.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSignature {
    /// Unix timestamp in seconds.
    pub timestamp: i64,
    /// Decoded 32-byte HMAC-SHA256 digest.
    pub v1_bytes: [u8; 32],
}

/// Parses `X-Signature: t=<unix_sec>,v1=<64-char-hex>` strictly.
///
/// Rejects missing, duplicate, non-numeric timestamps, and non-hex or wrong-length digests.
///
/// # Errors
///
/// Returns [`AppError::Unauthorized`] with `INVALID_SIGNATURE`.
pub fn parse_signature_header(header_value: &str) -> Result<ParsedSignature, AppError> {
    let mut timestamp: Option<i64> = None;
    let mut v1_hex: Option<&str> = None;

    for part in header_value.split(',') {
        let trimmed = part.trim();
        let Some((key, value)) = trimmed.split_once('=') else {
            return Err(AppError::unauthorized(
                "INVALID_SIGNATURE",
                "Malformed X-Signature header",
            ));
        };

        match key.trim() {
            "t" => {
                if timestamp.is_some() {
                    return Err(AppError::unauthorized(
                        "INVALID_SIGNATURE",
                        "Duplicate timestamp in X-Signature header",
                    ));
                }
                let parsed = value.trim().parse::<i64>().map_err(|_| {
                    AppError::unauthorized("INVALID_SIGNATURE", "Invalid X-Signature timestamp")
                })?;
                timestamp = Some(parsed);
            },
            "v1" => {
                if v1_hex.is_some() {
                    return Err(AppError::unauthorized(
                        "INVALID_SIGNATURE",
                        "Duplicate v1 digest in X-Signature header",
                    ));
                }
                v1_hex = Some(value.trim());
            },
            _ => {
                // Ignore unknown future signature versions per standard webhook practice.
            },
        }
    }

    let ts = timestamp.ok_or_else(|| {
        AppError::unauthorized("INVALID_SIGNATURE", "Missing timestamp in X-Signature")
    })?;
    let sig_hex = v1_hex.ok_or_else(|| {
        AppError::unauthorized("INVALID_SIGNATURE", "Missing v1 digest in X-Signature")
    })?;

    if sig_hex.len() != 64 {
        return Err(AppError::unauthorized(
            "INVALID_SIGNATURE",
            "Invalid v1 HMAC-SHA256 digest length",
        ));
    }

    let decoded = hex::decode(sig_hex)
        .map_err(|_| AppError::unauthorized("INVALID_SIGNATURE", "Invalid hex in v1 signature"))?;
    let v1_bytes: [u8; 32] = decoded.try_into().map_err(|_| {
        AppError::unauthorized("INVALID_SIGNATURE", "Invalid v1 HMAC-SHA256 digest length")
    })?;

    Ok(ParsedSignature {
        timestamp: ts,
        v1_bytes,
    })
}

/// Computes `HMAC-SHA256(secret, "{timestamp}.{raw_body}")` as raw 32 bytes.
///
/// # Errors
///
/// Returns [`AppError::Internal`] if HMAC initialization fails.
pub fn compute_hmac_bytes(
    secret: &str,
    timestamp: i64,
    raw_body: &[u8],
) -> Result<[u8; 32], AppError> {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).map_err(AppError::internal)?;
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(raw_body);
    let out: [u8; 32] = mac.finalize().into_bytes().into();
    Ok(out)
}

/// Computes the lowercase hex `v1` HMAC-SHA256 digest (also useful in tests and simulators).
///
/// # Errors
///
/// Returns [`AppError::Internal`] if HMAC initialization fails.
pub fn compute_hmac_hex(secret: &str, timestamp: i64, raw_body: &[u8]) -> Result<String, AppError> {
    Ok(hex::encode(compute_hmac_bytes(
        secret, timestamp, raw_body,
    )?))
}

/// Verifies `X-Signature` over the exact raw request bytes with replay window and constant-time
/// equality comparison.
///
/// # Errors
///
/// Returns [`AppError::Unauthorized`] with `INVALID_SIGNATURE` on missing, stale, future, or
/// mismatched signatures.
pub fn verify_webhook_signature(
    header_value: &str,
    raw_body: &[u8],
    secret: &str,
    now_secs: i64,
) -> Result<(), AppError> {
    let parsed = parse_signature_header(header_value)?;

    let age = now_secs.saturating_sub(parsed.timestamp).abs();
    if age > MAX_SIGNATURE_AGE_SECS {
        return Err(AppError::unauthorized(
            "INVALID_SIGNATURE",
            "Webhook signature timestamp is outside the 300s replay window",
        ));
    }

    let expected = compute_hmac_bytes(secret, parsed.timestamp, raw_body)?;
    if expected.ct_eq(&parsed.v1_bytes).into() {
        Ok(())
    } else {
        Err(AppError::unauthorized(
            "INVALID_SIGNATURE",
            "Webhook signature verification failed",
        ))
    }
}

fn unix_now_i64() -> i64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    i64::try_from(secs).unwrap_or(i64::MAX)
}

async fn process_payment_succeeded(
    state: &AppState,
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
    event: &PaymentWebhookEvent,
) -> Result<WebhookResponse, AppError> {
    let event_meta = json!({ "event_id": event.id, "amount": event.data.amount });
    let updated: Option<OrderRow> = sqlx::query_as(
        "WITH locked AS ( \
             SELECT id, status FROM orders WHERE id = $1 FOR UPDATE \
         ), updated AS ( \
             UPDATE orders o SET \
                 payment_status = 'PAID', \
                 status = CASE WHEN o.status = 'PLACED' THEN 'ACCEPTED' ELSE o.status END, \
                 accepted_at = CASE WHEN o.status = 'PLACED' THEN COALESCE(o.accepted_at, NOW()) ELSE o.accepted_at END \
             FROM locked l \
             WHERE o.id = l.id \
             RETURNING o.id, o.customer_id, o.restaurant_id, o.rider_id, o.status, o.payment_status, \
                       o.total, o.items, o.pickup_lat, o.pickup_lng, o.dropoff_lat, o.dropoff_lng, \
                       o.batched, o.placed_at, o.accepted_at, o.ready_at, o.assigned_at, \
                       o.picked_up_at, o.delivered_at, o.cancelled_at, (l.status = 'PLACED') AS accepted_now \
         ), ev AS ( \
             INSERT INTO order_events (order_id, from_status, to_status, actor_id, actor_role, metadata) \
             SELECT id, 'PLACED', 'ACCEPTED', NULL, 'payment_webhook', $2 \
             FROM updated WHERE accepted_now \
         ) \
         SELECT id, customer_id, restaurant_id, rider_id, status, payment_status, \
                total, items, pickup_lat, pickup_lng, dropoff_lat, dropoff_lng, \
                batched, placed_at, accepted_at, ready_at, assigned_at, \
                picked_up_at, delivered_at, cancelled_at \
         FROM updated",
    )
    .bind(event.data.order_id)
    .bind(&event_meta)
    .fetch_optional(&mut *tx)
    .await?;

    let Some(updated) = updated else {
        return Err(AppError::not_found("Order not found for payment webhook"));
    };

    tx.commit().await?;

    let order = updated.into_response()?;
    tracing::info!(
        event_id = %event.id,
        order_id = %order.id,
        order_status = %order.status,
        amount = event.data.amount,
        "payment.succeeded processed"
    );
    let redis = state.redis.clone();
    let order_for_task = order.clone();
    let post_commit = tokio::spawn(async move {
        publish_tracking_event(&redis, &order_for_task).await;
    });
    let _ = post_commit.await;

    Ok(WebhookResponse {
        status: "processed",
        event_id: event.id.clone(),
        order_id: Some(order.id),
        order_status: Some(order.status.to_string()),
    })
}

/// Handles signed payment webhooks (`POST /api/payments/webhook`).
///
/// Extracts raw `axum::body::Bytes` and verifies HMAC-SHA256 BEFORE JSON deserialization.
#[utoipa::path(
    post,
    path = "/api/payments/webhook",
    tag = "payments",
    request_body = PaymentWebhookEvent,
    responses(
        (status = 200, description = "Webhook processed or deduplicated", body = WebhookResponse),
        (status = 400, description = "Invalid webhook payload", body = crate::error::ErrorEnvelope),
        (status = 401, description = "Missing, expired, or invalid X-Signature", body = crate::error::ErrorEnvelope),
        (status = 404, description = "Referenced order not found", body = crate::error::ErrorEnvelope)
    )
)]
#[allow(clippy::too_many_lines)]
async fn handle_webhook(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<WebhookResponse>), AppError> {
    let sig_header = headers
        .get(SIGNATURE_HEADER)
        .ok_or_else(|| AppError::unauthorized("INVALID_SIGNATURE", "Missing X-Signature header"))?
        .to_str()
        .map_err(|_| {
            AppError::unauthorized("INVALID_SIGNATURE", "Invalid X-Signature header bytes")
        })?;

    verify_webhook_signature(
        sig_header,
        &body,
        &state.config.payment_webhook_secret,
        unix_now_i64(),
    )?;

    let raw_payload: Value = serde_json::from_slice(&body)
        .map_err(|err| AppError::bad_request("INVALID_PAYLOAD", format!("Invalid JSON: {err}")))?;
    let event: PaymentWebhookEvent = serde_json::from_value(raw_payload.clone())
        .map_err(|err| AppError::bad_request("INVALID_PAYLOAD", format!("Invalid JSON: {err}")))?;

    if event.id.trim().is_empty() || event.event_type.trim().is_empty() {
        return Err(AppError::bad_request(
            "VALIDATION_ERROR",
            "Webhook event id and type must be non-empty",
        ));
    }

    if event.id.chars().count() > 256 || event.event_type.chars().count() > 64 {
        // Preserve idempotent 200 acknowledgement for legacy events stored before this limit.
        let already_processed: Option<String> =
            sqlx::query_scalar("SELECT event_id FROM processed_webhooks WHERE event_id = $1")
                .bind(&event.id)
                .fetch_optional(&state.db)
                .await?;
        if already_processed.is_some() {
            tracing::info!(event_id = %event.id, "duplicate legacy payment webhook ignored");
            return Ok((
                StatusCode::OK,
                Json(WebhookResponse {
                    status: "duplicate",
                    event_id: event.id,
                    order_id: Some(event.data.order_id),
                    order_status: None,
                }),
            ));
        }
        return Err(AppError::bad_request(
            "VALIDATION_ERROR",
            "Webhook event id or type exceeds maximum allowed length",
        ));
    }

    if !event.data.amount.is_finite() || event.data.amount < 0.0 {
        return Err(AppError::bad_request(
            "VALIDATION_ERROR",
            "Webhook payment amount must be a finite non-negative number",
        ));
    }

    let mut tx = state.db.begin().await?;

    let inserted: Option<String> = sqlx::query_scalar(
        "INSERT INTO processed_webhooks (event_id, event_type, payload) \
         VALUES ($1, $2, $3) \
         ON CONFLICT (event_id) DO NOTHING \
         RETURNING event_id",
    )
    .bind(&event.id)
    .bind(&event.event_type)
    .bind(&raw_payload)
    .fetch_optional(&mut *tx)
    .await?;

    if inserted.is_none() {
        tx.commit().await?;
        tracing::info!(event_id = %event.id, "duplicate payment webhook ignored");
        return Ok((
            StatusCode::OK,
            Json(WebhookResponse {
                status: "duplicate",
                event_id: event.id,
                order_id: Some(event.data.order_id),
                order_status: None,
            }),
        ));
    }

    let response = match event.event_type.as_str() {
        "payment.succeeded" => process_payment_succeeded(&state, tx, &event).await?,
        "payment.failed" => {
            let existing: Option<(String,)> =
                sqlx::query_as("SELECT payment_status FROM orders WHERE id = $1 FOR UPDATE")
                    .bind(event.data.order_id)
                    .fetch_optional(&mut *tx)
                    .await?;

            let Some((payment_status,)) = existing else {
                return Err(AppError::not_found("Order not found for payment webhook"));
            };

            if payment_status == "PENDING" {
                sqlx::query(
                    "UPDATE orders SET payment_status = 'FAILED' \
                     WHERE id = $1 AND payment_status = 'PENDING'",
                )
                .bind(event.data.order_id)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            tracing::warn!(
                event_id = %event.id,
                order_id = %event.data.order_id,
                payment_status = %payment_status,
                "payment.failed recorded"
            );
            WebhookResponse {
                status: "processed",
                event_id: event.id,
                order_id: Some(event.data.order_id),
                order_status: None,
            }
        },
        _ => {
            tx.commit().await?;
            WebhookResponse {
                status: "ignored",
                event_id: event.id,
                order_id: None,
                order_status: None,
            }
        },
    };

    Ok((StatusCode::OK, Json(response)))
}

/// Registers payment webhook routes onto an [`OpenApiRouter`].
pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new().routes(routes!(handle_webhook))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use rstest::rstest;

    use super::*;

    const SECRET: &str = "whsec_aiopen_r2_test";

    #[test]
    fn verifies_valid_signature_and_rejects_tampered_or_stale() {
        let now = 1_700_000_000_i64;
        let body = br#"{"id":"evt_1","type":"payment.succeeded","data":{"order_id":"00000000-0000-0000-0000-000000000001","amount":19.99}}"#;
        let v1 = compute_hmac_hex(SECRET, now, body).unwrap();
        let header = format!("t={now},v1={v1}");

        assert!(verify_webhook_signature(&header, body, SECRET, now).is_ok());
        assert!(verify_webhook_signature(&header, body, SECRET, now + 300).is_ok());
        assert!(verify_webhook_signature(&header, body, SECRET, now - 300).is_ok());

        // Outside ±300s replay window.
        assert!(verify_webhook_signature(&header, body, SECRET, now + 301).is_err());
        assert!(verify_webhook_signature(&header, body, SECRET, now - 301).is_err());

        // Tampered whitespace byte invalidates signature.
        let mut tampered = body.to_vec();
        tampered.push(b' ');
        assert!(verify_webhook_signature(&header, &tampered, SECRET, now).is_err());

        // Wrong secret invalidates signature.
        assert!(verify_webhook_signature(&header, body, "wrong_secret", now).is_err());
    }

    #[rstest]
    #[case("")]
    #[case("t=123")]
    #[case("v1=deadbeef")]
    #[case("t=notanumber,v1=0000000000000000000000000000000000000000000000000000000000000000")]
    #[case("t=1,t=2,v1=0000000000000000000000000000000000000000000000000000000000000000")]
    #[case("t=1,v1=zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz")]
    fn parse_signature_rejects_malformed_headers(#[case] raw: &str) {
        assert!(parse_signature_header(raw).is_err());
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn prop_signature_round_trip_any_body(
            body in prop::collection::vec(any::<u8>(), 0..512),
            ts in 1_000_000_000_i64..2_000_000_000_i64,
            skew in -300_i64..=300_i64,
        ) {
            let v1 = compute_hmac_hex(SECRET, ts, &body).unwrap();
            let header = format!("t={ts},v1={v1}");
            prop_assert!(verify_webhook_signature(&header, &body, SECRET, ts + skew).is_ok());
        }

        #[test]
        fn prop_parse_and_verify_never_panic_on_arbitrary_input(
            hdr in "\\PC{0,160}",
            body in prop::collection::vec(any::<u8>(), 0..128),
        ) {
            let _ = parse_signature_header(&hdr);
            let _ = verify_webhook_signature(&hdr, &body, SECRET, 1_700_000_000);
        }
    }
}
