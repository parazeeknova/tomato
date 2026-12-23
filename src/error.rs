use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde_json::{Value, json};
use thiserror::Error;
use utoipa::ToSchema;

/// Wire-format error envelope mandated across all 4xx/5xx responses.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ErrorEnvelope {
    /// Error payload object.
    pub error: ErrorBody,
}

/// Inner error object inside [`ErrorEnvelope`].
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ErrorBody {
    /// Machine-readable `SCREAMING_SNAKE_CASE` error code.
    pub code: String,
    /// Human-readable description.
    pub message: String,
    /// Optional structured context object.
    pub details: Value,
}

/// Application error type mapped directly to HTTP status codes and [`ErrorEnvelope`].
#[derive(Debug, Error)]
pub enum AppError {
    /// Invalid client request input (`400 Bad Request`).
    #[error("{message}")]
    BadRequest {
        /// Machine-readable error code.
        code: &'static str,
        /// Human-readable message.
        message: String,
        /// Optional details payload.
        details: Value,
    },
    /// Missing or invalid credentials (`401 Unauthorized`).
    #[error("{message}")]
    Unauthorized {
        /// Machine-readable error code.
        code: &'static str,
        /// Human-readable message.
        message: String,
    },
    /// Authenticated actor lacks permissions (`403 Forbidden`).
    #[error("{message}")]
    Forbidden {
        /// Human-readable message.
        message: String,
    },
    /// Requested resource does not exist (`404 Not Found`).
    #[error("{message}")]
    NotFound {
        /// Human-readable message.
        message: String,
    },
    /// State machine, idempotency, or dispatch invariant conflict (`409 Conflict`).
    #[error("{message}")]
    Conflict {
        /// Machine-readable error code.
        code: &'static str,
        /// Human-readable message.
        message: String,
        /// Optional details payload.
        details: Value,
    },
    /// Upstream dependency temporarily unavailable (`503 Service Unavailable`).
    #[error("{message}")]
    ServiceUnavailable {
        /// Human-readable message.
        message: String,
    },
    /// Unexpected internal error (`500 Internal Server Error`).
    #[error("internal server error")]
    Internal(#[source] Box<dyn std::error::Error + Send + Sync>),
}

impl AppError {
    /// Returns the HTTP status code and wire-level error envelope fields.
    fn parts(&self) -> (StatusCode, &'static str, String, Value) {
        match self {
            Self::BadRequest {
                code,
                message,
                details,
            } => (
                StatusCode::BAD_REQUEST,
                code,
                message.clone(),
                details.clone(),
            ),
            Self::Unauthorized { code, message } => {
                (StatusCode::UNAUTHORIZED, code, message.clone(), json!({}))
            },
            Self::Forbidden { message } => (
                StatusCode::FORBIDDEN,
                "FORBIDDEN",
                message.clone(),
                json!({}),
            ),
            Self::NotFound { message } => (
                StatusCode::NOT_FOUND,
                "NOT_FOUND",
                message.clone(),
                json!({}),
            ),
            Self::Conflict {
                code,
                message,
                details,
            } => (StatusCode::CONFLICT, code, message.clone(), details.clone()),
            Self::ServiceUnavailable { message } => (
                StatusCode::SERVICE_UNAVAILABLE,
                "SERVICE_UNAVAILABLE",
                message.clone(),
                json!({}),
            ),
            Self::Internal(err) => {
                tracing::error!(error = %err, "unhandled internal error");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "INTERNAL_ERROR",
                    "An unexpected internal error occurred".to_owned(),
                    json!({}),
                )
            },
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, code, message, details) = self.parts();
        let envelope = ErrorEnvelope {
            error: ErrorBody {
                code: code.to_owned(),
                message,
                details,
            },
        };
        (status, Json(envelope)).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_maps_to_expected_status_and_code() {
        let err = AppError::Conflict {
            code: "INVALID_STATE_TRANSITION",
            message: "Cannot transition from DELIVERED to CANCELLED".to_owned(),
            details: json!({"from": "DELIVERED", "to": "CANCELLED"}),
        };
        let (status, code, message, details) = err.parts();
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(code, "INVALID_STATE_TRANSITION");
        assert!(message.contains("DELIVERED"));
        assert_eq!(details["from"], "DELIVERED");
    }
}
