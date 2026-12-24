//! SSE live order tracking backed by a single shared Redis `PSUBSCRIBE order:track:*`
//! multiplexer fanning out through an in-memory `DashMap<Uuid, broadcast::Sender<String>>`.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::header::{CACHE_CONTROL, HeaderName, HeaderValue};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use dashmap::DashMap;
use serde_json::json;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::BroadcastStream;
use tokio_util::sync::CancellationToken;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use uuid::Uuid;

use crate::AppState;
use crate::auth::AuthUser;
use crate::error::{AppError, AppPath};
use crate::eval::GeoPoint;
use crate::locations::{DEFAULT_SPEED_KMH, compute_phase_eta_seconds, read_rider_meta};
use crate::orders::models::OrderRow;
use crate::orders::state_machine::OrderStatus;

/// Broadcast channel buffer size per order topic.
const CHANNEL_CAPACITY: usize = 64;

/// Shared in-memory fan-out hub fed by one Redis `PSUBSCRIBE order:track:*` connection.
#[derive(Debug, Clone, Default)]
pub struct TrackingHub {
    channels: Arc<DashMap<Uuid, broadcast::Sender<String>>>,
}

impl TrackingHub {
    /// Creates an empty [`TrackingHub`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Subscribes to live tracking events for `order_id`.
    #[must_use]
    pub fn subscribe(&self, order_id: Uuid) -> broadcast::Receiver<String> {
        let entry = self
            .channels
            .entry(order_id)
            .or_insert_with(|| broadcast::channel(CHANNEL_CAPACITY).0);
        entry.subscribe()
    }

    /// Removes the topic entry if no active receivers remain.
    pub fn prune_if_empty(&self, order_id: Uuid) {
        self.channels
            .remove_if(&order_id, |_, tx| tx.receiver_count() == 0);
    }

    /// Publishes an event payload to all active subscribers for `order_id` and prunes empty topics.
    pub fn publish(&self, order_id: Uuid, payload: String) {
        if let Some(sender) = self.channels.get(&order_id)
            && sender.send(payload).is_err()
        {
            drop(sender);
            self.prune_if_empty(order_id);
        }
    }

    /// Returns the number of currently active order topics (useful for tests/metrics).
    #[must_use]
    pub fn active_topics(&self) -> usize {
        self.channels.len()
    }
}

/// RAII guard ensuring an order topic is pruned from [`TrackingHub`] immediately when the last
/// SSE subscriber disconnects—even if no further events are ever published for that order.
struct SubscriptionGuard {
    hub: TrackingHub,
    order_id: Uuid,
}

impl Drop for SubscriptionGuard {
    fn drop(&mut self) {
        self.hub.prune_if_empty(self.order_id);
    }
}

struct ShutdownStream<S> {
    inner: std::pin::Pin<Box<S>>,
    shutdown: std::pin::Pin<Box<tokio_util::sync::WaitForCancellationFutureOwned>>,
}

impl<S: tokio_stream::Stream> tokio_stream::Stream for ShutdownStream<S> {
    type Item = S::Item;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        if self.shutdown.as_mut().poll(cx).is_ready() {
            return std::task::Poll::Ready(None);
        }
        self.inner.as_mut().poll_next(cx)
    }
}

/// Spawns the single shared Redis `PSUBSCRIBE order:track:*` multiplexer task.
#[must_use]
pub fn spawn_pubsub_multiplexer(
    redis_url: String,
    hub: TrackingHub,
    shutdown: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let client = match redis::Client::open(redis_url.as_str()) {
            Ok(c) => c,
            Err(err) => {
                tracing::error!(error = %err, "invalid Redis URL for tracking PSUBSCRIBE");
                return;
            },
        };

        loop {
            if shutdown.is_cancelled() {
                tracing::debug!("tracking pubsub multiplexer stopped");
                break;
            }

            let connect_res = tokio::select! {
                () = shutdown.cancelled() => {
                    tracing::debug!("tracking pubsub multiplexer stopped during connect");
                    return;
                }
                res = tokio::time::timeout(Duration::from_secs(5), client.get_async_pubsub()) => res,
            };
            let mut pubsub = match connect_res {
                Ok(Ok(p)) => p,
                Ok(Err(err)) => {
                    tracing::warn!(error = %err, "failed to open Redis pubsub connection; retrying");
                    tokio::select! {
                        () = shutdown.cancelled() => return,
                        () = tokio::time::sleep(Duration::from_millis(500)) => continue,
                    }
                },
                Err(_) => {
                    tracing::warn!("timed out opening Redis pubsub connection; retrying");
                    continue;
                },
            };

            let sub_res = tokio::select! {
                () = shutdown.cancelled() => {
                    tracing::debug!("tracking pubsub multiplexer stopped during subscribe");
                    return;
                }
                res = tokio::time::timeout(Duration::from_secs(5), pubsub.psubscribe("order:track:*")) => res,
            };
            if !matches!(sub_res, Ok(Ok(()))) {
                tracing::warn!("PSUBSCRIBE order:track:* failed or timed out; retrying");
                tokio::select! {
                    () = shutdown.cancelled() => return,
                    () = tokio::time::sleep(Duration::from_millis(500)) => continue,
                }
            }

            tracing::debug!("tracking PSUBSCRIBE order:track:* active");
            let mut stream = pubsub.on_message();
            loop {
                tokio::select! {
                    () = shutdown.cancelled() => {
                        tracing::debug!("tracking pubsub multiplexer shutting down");
                        return;
                    }
                    maybe_msg = stream.next() => {
                        let Some(msg) = maybe_msg else {
                            tracing::warn!("Redis pubsub stream ended; reconnecting");
                            break;
                        };
                        let channel = msg.get_channel_name();
                        let Some(raw_id) = channel.strip_prefix("order:track:") else {
                            continue;
                        };
                        let Ok(order_id) = Uuid::parse_str(raw_id) else {
                            continue;
                        };
                        if let Ok(payload) = msg.get_payload::<String>() {
                            hub.publish(order_id, payload);
                        }
                    }
                }
            }
        }
    })
}

async fn build_initial_snapshot(state: &AppState, row: &OrderRow) -> Result<String, AppError> {
    let status = row
        .status
        .parse::<OrderStatus>()
        .map_err(|err| AppError::internal(std::io::Error::other(err)))?;
    let rider_meta = if let Some(rider_id) = row.rider_id {
        read_rider_meta(&state.redis, rider_id).await
    } else {
        None
    };

    let (rider_loc, speed_kmh) = rider_meta
        .map_or((None, DEFAULT_SPEED_KMH), |(loc, speed, ..)| {
            (Some(loc), speed)
        });

    let eta_seconds = compute_phase_eta_seconds(
        status,
        GeoPoint {
            lat: row.pickup_lat,
            lng: row.pickup_lng,
        },
        GeoPoint {
            lat: row.dropoff_lat,
            lng: row.dropoff_lng,
        },
        rider_loc,
        speed_kmh,
    );

    let snapshot = json!({
        "event_type": "SNAPSHOT",
        "order_id": row.id,
        "status": row.status,
        "payment_status": row.payment_status,
        "rider_id": row.rider_id,
        "rider_location": rider_loc.map(|p| json!({ "lat": p.lat, "lng": p.lng })),
        "speed_kmh": rider_meta.map(|(_, s, _, _)| s),
        "eta_seconds": eta_seconds,
        "timestamp": Utc::now(),
    });

    Ok(snapshot.to_string())
}

/// Streams real-time order status, rider location, and ETA updates over SSE.
///
/// Accepts JWT via `Authorization: Bearer <token>` OR `?token=<jwt>` query param.
#[utoipa::path(
    get,
    path = "/api/orders/{id}/track",
    tag = "tracking",
    params(("id" = Uuid, Path, description = "Order UUID")),
    responses(
        (status = 200, description = "Server-Sent Events stream (event: tracking_update)"),
        (status = 400, description = "Invalid order UUID", body = crate::error::ErrorEnvelope),
        (status = 401, description = "Unauthorized", body = crate::error::ErrorEnvelope),
        (status = 403, description = "Forbidden", body = crate::error::ErrorEnvelope),
        (status = 404, description = "Order not found", body = crate::error::ErrorEnvelope)
    )
)]
async fn track_order(
    State(state): State<AppState>,
    user: AuthUser,
    AppPath(order_id): AppPath<Uuid>,
) -> Result<Response, AppError> {
    let Some(initial_auth_row) = OrderRow::fetch_by_id(&state.db, order_id).await? else {
        return Err(AppError::not_found("Order not found"));
    };
    user.require_order_participant(
        initial_auth_row.customer_id,
        initial_auth_row.restaurant_id,
        initial_auth_row.rider_id,
    )?;

    // Subscribe AFTER authorization and BEFORE fetching the authoritative snapshot row so no
    // state transition committed between DB read and subscription is ever lost. Guard drops on any
    // early error or client disconnect.
    let rx = state.tracking_hub.subscribe(order_id);
    let guard = SubscriptionGuard {
        hub: state.tracking_hub.clone(),
        order_id,
    };
    let Some(row) = OrderRow::fetch_by_id(&state.db, order_id).await? else {
        return Err(AppError::not_found("Order not found"));
    };
    user.require_order_participant(row.customer_id, row.restaurant_id, row.rider_id)?;
    let initial = build_initial_snapshot(&state, &row).await?;

    let initial_stream = tokio_stream::once(Ok::<Event, Infallible>(
        Event::default().event("tracking_update").data(initial),
    ));
    let live_stream = BroadcastStream::new(rx).filter_map(move |item| {
        let _keep_alive_guard = &guard;
        item.ok().map(|data| {
            Ok::<Event, Infallible>(Event::default().event("tracking_update").data(data))
        })
    });

    let shutdown_fut = Box::pin(state.shutdown.clone().cancelled_owned());
    let combined = ShutdownStream {
        inner: Box::pin(initial_stream.chain(live_stream)),
        shutdown: shutdown_fut,
    };
    let sse = Sse::new(combined).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keep-alive"),
    );

    let mut resp = sse.into_response();
    let headers = resp.headers_mut();
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-transform"),
    );
    headers.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    Ok(resp)
}

/// Registers tracking SSE routes onto an [`OpenApiRouter`].
pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new().routes(routes!(track_order))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hub_broadcasts_and_prunes_closed_topics_without_publish() {
        let hub = TrackingHub::new();
        let id = Uuid::new_v4();
        let mut rx = hub.subscribe(id);
        let guard = SubscriptionGuard {
            hub: hub.clone(),
            order_id: id,
        };
        assert_eq!(hub.active_topics(), 1);

        hub.publish(id, "{\"ok\":true}".to_owned());
        let received = rx.recv().await.unwrap();
        assert_eq!(received, "{\"ok\":true}");

        // Dropping receiver + guard prunes immediately even without another publish.
        drop(rx);
        drop(guard);
        assert_eq!(hub.active_topics(), 0);
    }
}
