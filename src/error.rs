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
    /// Constructs a `400 Bad Request` error with an empty details object.
    #[must_use]
    pub fn bad_request(code: &'static str, message: impl Into<String>) -> Self {
        Self::BadRequest {
            code,
            message: message.into(),
            details: json!({}),
        }
    }

    /// Constructs a `401 Unauthorized` error.
    #[must_use]
    pub fn unauthorized(code: &'static str, message: impl Into<String>) -> Self {
        Self::Unauthorized {
            code,
            message: message.into(),
        }
    }

    /// Constructs a `403 Forbidden` error.
    #[must_use]
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::Forbidden {
            message: message.into(),
        }
    }

    /// Constructs a `404 Not Found` error.
    #[must_use]
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::NotFound {
            message: message.into(),
        }
    }

    /// Constructs a `500 Internal Server Error` wrapping any thread-safe error.
    #[must_use]
    pub fn internal(err: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Internal(Box::new(err))
    }

    /// Returns the HTTP status code and wire-level error envelope fields.
    #[must_use]
    pub fn into_envelope(self) -> (StatusCode, ErrorEnvelope) {
        let (status, code, message, details) = self.parts();
        (
            status,
            ErrorEnvelope {
                error: ErrorBody {
                    code: code.to_owned(),
                    message,
                    details,
                },
            },
        )
    }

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

impl From<sqlx::Error> for AppError {
    fn from(err: sqlx::Error) -> Self {
        tracing::error!(error = %err, "database error");
        Self::internal(err)
    }
}

impl From<redis::RedisError> for AppError {
    fn from(err: redis::RedisError) -> Self {
        tracing::error!(error = %err, "redis error");
        Self::internal(err)
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, envelope) = self.into_envelope();
        (status, Json(envelope)).into_response()
    }
}

/// JSON extractor that converts Axum [`axum::extract::rejection::JsonRejection`] into the
/// unified `{"error": ...}` [`AppError`] envelope (`400 Bad Request`).
#[derive(Debug)]
pub struct AppJson<T>(pub T);

impl<S, T> axum::extract::FromRequest<S> for AppJson<T>
where
    T: serde::de::DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = AppError;

    async fn from_request(req: axum::extract::Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            Err(rejection) => Err(AppError::bad_request(
                "INVALID_PAYLOAD",
                rejection.body_text(),
            )),
        }
    }
}

/// Path extractor that converts Axum [`axum::extract::rejection::PathRejection`] into the
/// unified `{"error": ...}` [`AppError`] envelope (`400 Bad Request`).
#[derive(Debug)]
pub struct AppPath<T>(pub T);

impl<S, T> axum::extract::FromRequestParts<S> for AppPath<T>
where
    T: serde::de::DeserializeOwned + Send,
    S: Send + Sync,
{
    type Rejection = AppError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        match axum::extract::Path::<T>::from_request_parts(parts, state).await {
            Ok(axum::extract::Path(value)) => Ok(Self(value)),
            Err(rejection) => Err(AppError::bad_request(
                "INVALID_PATH_PARAM",
                rejection.body_text(),
            )),
        }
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

    #[test]
    fn internal_error_never_leaks_raw_error_details() {
        let err = AppError::internal(std::io::Error::other("secret postgres password leak"));
        let (status, envelope) = err.into_envelope();
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(envelope.error.code, "INTERNAL_ERROR");
        assert!(!envelope.error.message.contains("secret"));
    }
}
