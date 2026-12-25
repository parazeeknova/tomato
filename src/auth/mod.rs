//! JWT issuance/verification, `Role` enum, `AuthUser` extractor, and RBAC helpers.

use std::fmt;
use std::str::FromStr;

use axum::Json;
use axum::extract::{FromRequestParts, State};
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use uuid::Uuid;

use crate::AppState;
use crate::error::AppError;

/// Default JWT lifetime (24 hours).
pub const DEFAULT_TOKEN_TTL_SECS: usize = 86_400;

/// Maximum accepted JWT byte length to prevent pathological allocations on decode.
pub const MAX_TOKEN_BYTES: usize = 4_096;

/// Allowed clock-skew leeway in seconds when checking `exp`.
pub const JWT_LEEWAY_SECS: u64 = 5;

/// Actor roles persisted in `users.role` and encoded in JWT claims.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Places orders, tracks own orders, cancels before pickup.
    Customer,
    /// Accepts and marks own restaurant orders `READY`.
    Restaurant,
    /// Reports GPS location, accepts dispatch offers, delivers assigned orders.
    Rider,
    /// Full operational and administrative access.
    Admin,
}

impl Role {
    /// Returns the canonical lowercase database/wire representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Customer => "customer",
            Self::Restaurant => "restaurant",
            Self::Rider => "rider",
            Self::Admin => "admin",
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Role {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "customer" => Ok(Self::Customer),
            "restaurant" => Ok(Self::Restaurant),
            "rider" => Ok(Self::Rider),
            "admin" => Ok(Self::Admin),
            other => Err(format!("invalid role '{other}'")),
        }
    }
}

/// HS256 JWT claims.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claims {
    /// Actor UUID (`users.id`).
    pub sub: Uuid,
    /// Actor role.
    pub role: Role,
    /// Issued-at Unix timestamp in seconds.
    pub iat: usize,
    /// Expiration Unix timestamp in seconds.
    pub exp: usize,
}

/// Authenticated caller extracted from `Authorization: Bearer <jwt>` or `?token=<jwt>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthUser {
    /// Authenticated actor UUID (`users.id`).
    pub id: Uuid,
    /// Authenticated actor role.
    pub role: Role,
}

impl AuthUser {
    /// Ensures the caller holds one of the allowed roles (`403 FORBIDDEN` otherwise).
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Forbidden`] if `self.role` is not in `allowed`.
    pub fn require_roles(&self, allowed: &[Role]) -> Result<(), AppError> {
        if allowed.contains(&self.role) {
            Ok(())
        } else {
            Err(AppError::forbidden(format!(
                "Role '{}' is not permitted to perform this action",
                self.role
            )))
        }
    }

    /// Ensures the caller is either `target_id` or an [`Role::Admin`].
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Forbidden`] otherwise.
    pub fn require_self_or_admin(&self, target_id: Uuid) -> Result<(), AppError> {
        if self.role == Role::Admin || self.id == target_id {
            Ok(())
        } else {
            Err(AppError::forbidden(
                "You do not have permission to access this actor's resource",
            ))
        }
    }

    /// Ensures the caller owns the order, runs the restaurant, is assigned as rider, or is admin.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Forbidden`] otherwise.
    pub fn require_order_participant(
        &self,
        customer_id: Uuid,
        restaurant_id: Uuid,
        rider_id: Option<Uuid>,
    ) -> Result<(), AppError> {
        let is_participant = self.role == Role::Admin
            || self.id == customer_id
            || self.id == restaurant_id
            || rider_id == Some(self.id);

        if is_participant {
            Ok(())
        } else {
            Err(AppError::forbidden(
                "You do not have permission to access this order",
            ))
        }
    }
}

/// Returns the current Unix epoch timestamp in seconds.
#[must_use]
pub fn unix_now_secs() -> usize {
    usize::try_from(jsonwebtoken::get_current_timestamp()).unwrap_or(0)
}

/// Issues a signed HS256 JWT with [`DEFAULT_TOKEN_TTL_SECS`] validity.
///
/// # Errors
///
/// Returns [`AppError`] if the signing secret is invalid or encoding fails.
pub fn issue_token(user_id: Uuid, role: Role, secret: &str) -> Result<String, AppError> {
    issue_token_with_ttl(
        user_id,
        role,
        secret,
        unix_now_secs(),
        DEFAULT_TOKEN_TTL_SECS,
    )
}

/// Issues a signed HS256 JWT with explicit `now_secs` and `ttl_secs` (useful for boundary tests).
///
/// # Errors
///
/// Returns [`AppError`] if encoding fails.
pub fn issue_token_with_ttl(
    user_id: Uuid,
    role: Role,
    secret: &str,
    now_secs: usize,
    ttl_secs: usize,
) -> Result<String, AppError> {
    if secret.is_empty() {
        return Err(AppError::unauthorized(
            "INVALID_TOKEN",
            "JWT signing secret cannot be empty",
        ));
    }

    let claims = Claims {
        sub: user_id,
        role,
        iat: now_secs,
        exp: now_secs.saturating_add(ttl_secs),
    };

    let key = EncodingKey::from_secret(secret.as_bytes()).map_err(AppError::internal)?;
    let header = Header::new(Algorithm::HS256);
    encode(&header, &claims, &key).map_err(AppError::internal)
}

/// Verifies an HS256 JWT and returns its validated [`Claims`].
///
/// Explicitly locks the algorithm to `HS256` to reject `alg: none` and algorithm confusion
/// attacks, rejects oversized/control-character tokens, and requires `sub`, `iat`, and `exp`.
///
/// # Errors
///
/// Returns [`AppError::Unauthorized`] with `TOKEN_EXPIRED` or `INVALID_TOKEN`.
pub fn verify_token(token: &str, secret: &str) -> Result<Claims, AppError> {
    static VALIDATION: std::sync::LazyLock<Validation> = std::sync::LazyLock::new(|| {
        let mut v = Validation::new(Algorithm::HS256);
        v.validate_exp = true;
        v.leeway = JWT_LEEWAY_SECS;
        v.set_required_spec_claims(&["exp", "sub", "iat"]);
        v
    });

    if token.is_empty()
        || token.len() > MAX_TOKEN_BYTES
        || token
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(AppError::unauthorized(
            "INVALID_TOKEN",
            "Malformed authentication token",
        ));
    }

    if secret.is_empty() {
        return Err(AppError::unauthorized(
            "INVALID_TOKEN",
            "Invalid authentication token",
        ));
    }

    let key = DecodingKey::from_secret(secret.as_bytes())
        .map_err(|_| AppError::unauthorized("INVALID_TOKEN", "Invalid authentication token"))?;

    let data = decode::<Claims>(token, &key, &VALIDATION).map_err(|err| {
        if *err.kind() == jsonwebtoken::errors::ErrorKind::ExpiredSignature {
            AppError::unauthorized("TOKEN_EXPIRED", "Authentication token has expired")
        } else {
            AppError::unauthorized("INVALID_TOKEN", "Invalid authentication token")
        }
    })?;

    Ok(data.claims)
}

/// Extracts a bearer token from an HTTP `Authorization` header value.
///
/// # Errors
///
/// Returns [`AppError::Unauthorized`] if the scheme is not `Bearer` or the token is
/// empty/malformed.
pub fn extract_token_from_header(header_value: &str) -> Result<&str, AppError> {
    let trimmed = header_value.trim();
    let Some((scheme, rest)) = trimmed.split_once(' ') else {
        return Err(AppError::unauthorized(
            "INVALID_TOKEN",
            "Authorization header must use 'Bearer <token>' format",
        ));
    };

    if !scheme.eq_ignore_ascii_case("bearer") {
        return Err(AppError::unauthorized(
            "INVALID_TOKEN",
            "Authorization scheme must be Bearer",
        ));
    }

    let token = rest.trim();
    if token.is_empty() || token.contains(char::is_whitespace) {
        return Err(AppError::unauthorized(
            "INVALID_TOKEN",
            "Authorization bearer token is missing or malformed",
        ));
    }

    Ok(token)
}

/// Extracts `?token=<jwt>` from a raw URL query string.
///
/// Rejects empty or duplicate `token` query parameters to prevent parameter-pollution smuggling.
///
/// # Errors
///
/// Returns [`AppError::Unauthorized`] when `token` is present but empty or duplicated.
pub fn extract_token_from_query(query: Option<&str>) -> Result<Option<&str>, AppError> {
    let Some(raw_query) = query else {
        return Ok(None);
    };

    let mut found: Option<&str> = None;
    for pair in raw_query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let Some((key, value)) = pair.split_once('=') else {
            if pair == "token" {
                return Err(AppError::unauthorized(
                    "INVALID_TOKEN",
                    "Query token parameter cannot be empty",
                ));
            }
            continue;
        };
        if key == "token" {
            if found.is_some() {
                return Err(AppError::unauthorized(
                    "INVALID_TOKEN",
                    "Duplicate token query parameters are not allowed",
                ));
            }
            if value.is_empty() {
                return Err(AppError::unauthorized(
                    "INVALID_TOKEN",
                    "Query token parameter cannot be empty",
                ));
            }
            found = Some(value);
        }
    }

    Ok(found)
}

impl FromRequestParts<AppState> for AuthUser {
    type Rejection = AppError;

    fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        let result = (|| {
            if let Some(claims) = parts.extensions.get::<Claims>() {
                return Ok(Self {
                    id: claims.sub,
                    role: claims.role,
                });
            }

            // If an Authorization header is present, NEVER fall back to `?token=`.
            let token = match parts.headers.get(AUTHORIZATION) {
                Some(header_val) => {
                    let raw = header_val.to_str().map_err(|_| {
                        AppError::unauthorized(
                            "INVALID_TOKEN",
                            "Invalid Authorization header bytes",
                        )
                    })?;
                    extract_token_from_header(raw)?
                },
                None => extract_token_from_query(parts.uri.query())?.ok_or_else(|| {
                    AppError::unauthorized("MISSING_AUTH", "Missing authentication token")
                })?,
            };

            let claims = verify_token(token, &state.config.jwt_secret)?;
            Ok(Self {
                id: claims.sub,
                role: claims.role,
            })
        })();

        std::future::ready(result)
    }
}

/// Response body for `GET /api/auth/me`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MeResponse {
    /// Authenticated actor UUID.
    pub id: Uuid,
    /// Authenticated actor role.
    pub role: Role,
}

/// Returns the authenticated caller's ID and role.
#[utoipa::path(
    get,
    path = "/api/auth/me",
    tag = "auth",
    responses(
        (status = 200, description = "Authenticated actor identity", body = MeResponse),
        (status = 401, description = "Missing or invalid JWT", body = crate::error::ErrorEnvelope)
    )
)]
async fn me(user: AuthUser) -> Json<MeResponse> {
    Json(MeResponse {
        id: user.id,
        role: user.role,
    })
}

/// Advisory transaction lock key serializing lazy creation of the shared demo restaurant.
const DEMO_RESTAURANT_LOCK_KEY: i64 = 0x546f_6d61_746f_0001;

/// Display name used to locate/reuse the demo restaurant row without hardcoded UUIDs.
const DEMO_RESTAURANT_NAME: &str = "Tomato Demo Kitchen";

/// Constant-time string comparison using SHA-256 digests so input lengths are never leaked.
fn ct_eq_secret(actual: &str, expected: &str) -> bool {
    use sha2::{Digest, Sha256};
    use subtle::ConstantTimeEq;

    let actual_hash = Sha256::digest(actual.as_bytes());
    let expected_hash = Sha256::digest(expected.as_bytes());
    actual_hash.ct_eq(&expected_hash).into()
}

/// Request body for `POST /api/auth/login`.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct LoginRequest {
    /// Account email address.
    pub email: String,
    /// Account password.
    pub password: String,
}

/// Response body for `POST /api/auth/login`.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct LoginResponse {
    /// Authenticated actor UUID.
    pub id: Uuid,
    /// Assigned role (always `customer` for demo login).
    pub role: Role,
    /// Logged-in email address.
    pub email: String,
    /// Signed HS256 bearer JWT.
    pub token: String,
    /// Demo restaurant UUID available for creating sample orders from the dashboard.
    pub demo_restaurant_id: Uuid,
    /// Default order UUID belonging to this demo account.
    pub default_order_id: Option<Uuid>,
}

/// Authenticates the demo customer account for the dashboard AI support chat.
///
/// Always uses constant-time comparison and only issues a least-privilege `customer` JWT.
/// Returns `404 NOT_FOUND` when `DEMO_LOGIN_ENABLED=false`.
#[utoipa::path(
    post,
    path = "/api/auth/login",
    tag = "auth",
    request_body = LoginRequest,
    responses(
        (status = 200, description = "Authenticated demo customer session", body = LoginResponse),
        (status = 401, description = "Invalid credentials", body = crate::error::ErrorEnvelope),
        (status = 404, description = "Demo login disabled", body = crate::error::ErrorEnvelope)
    )
)]
async fn login(
    State(state): State<AppState>,
    crate::error::AppJson(req): crate::error::AppJson<LoginRequest>,
) -> Result<Json<LoginResponse>, AppError> {
    if !state.config.demo_login_enabled {
        return Err(AppError::not_found("Demo login is disabled"));
    }

    let email_norm = req.email.trim().to_ascii_lowercase();
    let expected_email = state.config.demo_login_email.to_ascii_lowercase();
    let email_ok = ct_eq_secret(&email_norm, &expected_email);
    let pass_ok = ct_eq_secret(&req.password, &state.config.demo_login_password);

    if !(email_ok && pass_ok) {
        return Err(AppError::unauthorized(
            "INVALID_CREDENTIALS",
            "Invalid email or password",
        ));
    }

    // Mint a fresh dynamic customer UUID per login so every visitor gets an isolated tenant and
    // independent rate-limit bucket (never sharing orders or colliding on fixed IDs).
    let customer_id = Uuid::new_v4();
    let order_id = Uuid::new_v4();

    let mut tx = state.db.begin().await?;

    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(DEMO_RESTAURANT_LOCK_KEY)
        .execute(&mut *tx)
        .await?;

    let restaurant_id = if let Some(existing) = sqlx::query_scalar::<_, Uuid>(
        "SELECT r.id FROM restaurants r \
         INNER JOIN users u ON u.id = r.id \
         WHERE u.name = $1 \
         ORDER BY u.created_at ASC LIMIT 1",
    )
    .bind(DEMO_RESTAURANT_NAME)
    .fetch_optional(&mut *tx)
    .await?
    {
        existing
    } else {
        let new_restaurant_id = Uuid::new_v4();
        sqlx::query("INSERT INTO users (id, role, name) VALUES ($1, 'restaurant', $2)")
            .bind(new_restaurant_id)
            .bind(DEMO_RESTAURANT_NAME)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO restaurants (id, lat, lng) VALUES ($1, 12.9716, 77.5946)")
            .bind(new_restaurant_id)
            .execute(&mut *tx)
            .await?;
        new_restaurant_id
    };

    sqlx::query("INSERT INTO users (id, role, name) VALUES ($1, 'customer', 'Demo Customer')")
        .bind(customer_id)
        .execute(&mut *tx)
        .await?;

    let items = serde_json::json!([
        { "name": "Margherita Pizza", "qty": 1, "price": 299.0 }
    ]);
    sqlx::query(
        "INSERT INTO orders \
         (id, customer_id, restaurant_id, status, payment_status, total, items, \
          pickup_lat, pickup_lng, dropoff_lat, dropoff_lng) \
         VALUES ($1, $2, $3, 'PLACED', 'PENDING', 299.0, $4, \
                 12.9716, 77.5946, 12.9780, 77.6020)",
    )
    .bind(order_id)
    .bind(customer_id)
    .bind(restaurant_id)
    .bind(items)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    let token = issue_token(customer_id, Role::Customer, &state.config.jwt_secret)?;
    Ok(Json(LoginResponse {
        id: customer_id,
        role: Role::Customer,
        email: state.config.demo_login_email.clone(),
        token,
        demo_restaurant_id: restaurant_id,
        default_order_id: Some(order_id),
    }))
}

/// Registers auth routes onto an [`OpenApiRouter`].
pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(me))
        .routes(routes!(login))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use rstest::rstest;

    use super::*;

    const SECRET: &str = "unit_test_jwt_secret_at_least_32_bytes_long";

    #[rstest]
    #[case(Role::Customer, "customer")]
    #[case(Role::Restaurant, "restaurant")]
    #[case(Role::Rider, "rider")]
    #[case(Role::Admin, "admin")]
    fn role_round_trips_string_and_serde(#[case] role: Role, #[case] expected: &str) {
        assert_eq!(role.as_str(), expected);
        assert_eq!(role.to_string(), expected);
        assert_eq!(Role::from_str(expected).ok(), Some(role));
        let json = serde_json::to_string(&role).unwrap();
        assert_eq!(json, format!("\"{expected}\""));
        assert_eq!(serde_json::from_str::<Role>(&json).ok(), Some(role));
    }

    #[rstest]
    #[case("CUSTOMER")]
    #[case("superadmin")]
    #[case("")]
    #[case(" rider ")]
    fn role_rejects_invalid_strings(#[case] raw: &str) {
        assert!(Role::from_str(raw).is_err());
    }

    #[test]
    fn jwt_issue_and_verify_round_trip_all_roles() {
        for role in [Role::Customer, Role::Restaurant, Role::Rider, Role::Admin] {
            let id = Uuid::new_v4();
            let token = issue_token(id, role, SECRET).unwrap();
            let claims = verify_token(&token, SECRET).unwrap();
            assert_eq!(claims.sub, id);
            assert_eq!(claims.role, role);
            assert!(claims.exp > claims.iat);
        }
    }

    #[test]
    fn jwt_rejects_wrong_secret_and_tampered_payload() {
        let id = Uuid::new_v4();
        let token = issue_token(id, Role::Customer, SECRET).unwrap();

        let err = verify_token(&token, "completely_different_secret_value_123").unwrap_err();
        assert!(matches!(
            err,
            AppError::Unauthorized {
                code: "INVALID_TOKEN",
                ..
            }
        ));

        // Flip a character in the middle of the payload segment (privilege escalation attempt).
        let mut parts: Vec<String> = token.split('.').map(ToOwned::to_owned).collect();
        assert_eq!(parts.len(), 3);
        let mut chars: Vec<char> = parts[1].chars().collect();
        let idx = chars.len() / 2;
        chars[idx] = if chars[idx] == 'a' { 'b' } else { 'a' };
        parts[1] = chars.into_iter().collect();
        let tampered = parts.join(".");

        assert!(verify_token(&tampered, SECRET).is_err());
    }

    #[test]
    fn jwt_rejects_alg_none_and_hs512_confusion() {
        // Unsigned alg:none JWT.
        let unsigned = "eyJhbGciOiJub25lIiwidHlwIjoiSldUIn0.\
                        eyJzdWIiOiIwMDAwMDAwMC0wMDAwLTAwMDAtMDAwMC0wMDAwMDAwMDAwMDEiLCJyb2xlIjoiYWRtaW4iLCJpYXQiOjE3MDAwMDAwMDAsImV4cCI6OTk5OTk5OTk5OX0.";
        assert!(verify_token(unsigned, SECRET).is_err());

        // HS512-signed JWT must be rejected because we lock strictly to HS256.
        let key = EncodingKey::from_secret(SECRET.as_bytes()).unwrap();
        let claims = Claims {
            sub: Uuid::new_v4(),
            role: Role::Admin,
            iat: unix_now_secs(),
            exp: unix_now_secs() + 3600,
        };
        let hs512 = encode(&Header::new(Algorithm::HS512), &claims, &key).unwrap();
        assert!(verify_token(&hs512, SECRET).is_err());
    }

    #[test]
    fn jwt_rejects_expired_beyond_leeway_and_accepts_within_window() {
        let id = Uuid::new_v4();
        let now = unix_now_secs();

        let expired = issue_token_with_ttl(id, Role::Rider, SECRET, now - 120, 60).unwrap();
        let err = verify_token(&expired, SECRET).unwrap_err();
        assert!(matches!(
            err,
            AppError::Unauthorized {
                code: "TOKEN_EXPIRED",
                ..
            }
        ));

        let valid = issue_token_with_ttl(id, Role::Rider, SECRET, now - 10, 60).unwrap();
        assert_eq!(verify_token(&valid, SECRET).unwrap().sub, id);
    }

    #[rstest]
    #[case("Bearer abc.def.ghi", Ok("abc.def.ghi"))]
    #[case("bearer abc.def.ghi", Ok("abc.def.ghi"))]
    #[case("  BEARER   abc.def.ghi  ", Ok("abc.def.ghi"))]
    #[case("Basic dXNlcjpwYXNz", Err(()))]
    #[case("Bearer", Err(()))]
    #[case("Bearer    ", Err(()))]
    #[case("Bearer tok1 tok2", Err(()))]
    #[case("abc.def.ghi", Err(()))]
    fn header_extraction_edge_cases(#[case] raw: &str, #[case] expected: Result<&str, ()>) {
        let actual = extract_token_from_header(raw).map_err(|_| ());
        assert_eq!(actual, expected);
    }

    #[rstest]
    #[case(None, Ok(None))]
    #[case(Some(""), Ok(None))]
    #[case(Some("foo=bar"), Ok(None))]
    #[case(Some("token=abc.def.ghi"), Ok(Some("abc.def.ghi")))]
    #[case(Some("foo=1&token=abc.def.ghi&bar=2"), Ok(Some("abc.def.ghi")))]
    #[case(Some("token="), Err(()))]
    #[case(Some("token"), Err(()))]
    #[case(Some("token=a&token=b"), Err(()))]
    fn query_extraction_edge_cases(
        #[case] raw: Option<&str>,
        #[case] expected: Result<Option<&str>, ()>,
    ) {
        let actual = extract_token_from_query(raw).map_err(|_| ());
        assert_eq!(actual, expected);
    }

    #[test]
    fn rbac_helpers_enforce_ownership_and_admin_override() {
        let customer = Uuid::new_v4();
        let restaurant = Uuid::new_v4();
        let rider = Uuid::new_v4();
        let stranger = Uuid::new_v4();

        let admin_user = AuthUser {
            id: Uuid::new_v4(),
            role: Role::Admin,
        };
        let cust_user = AuthUser {
            id: customer,
            role: Role::Customer,
        };
        let rest_user = AuthUser {
            id: restaurant,
            role: Role::Restaurant,
        };
        let rider_user = AuthUser {
            id: rider,
            role: Role::Rider,
        };
        let stranger_user = AuthUser {
            id: stranger,
            role: Role::Customer,
        };

        assert!(
            cust_user
                .require_roles(&[Role::Customer, Role::Admin])
                .is_ok()
        );
        assert!(
            cust_user
                .require_roles(&[Role::Rider, Role::Admin])
                .is_err()
        );

        assert!(cust_user.require_self_or_admin(customer).is_ok());
        assert!(cust_user.require_self_or_admin(stranger).is_err());
        assert!(admin_user.require_self_or_admin(stranger).is_ok());

        assert!(
            cust_user
                .require_order_participant(customer, restaurant, Some(rider))
                .is_ok()
        );
        assert!(
            rest_user
                .require_order_participant(customer, restaurant, Some(rider))
                .is_ok()
        );
        assert!(
            rider_user
                .require_order_participant(customer, restaurant, Some(rider))
                .is_ok()
        );
        assert!(
            admin_user
                .require_order_participant(customer, restaurant, Some(rider))
                .is_ok()
        );
        assert!(
            stranger_user
                .require_order_participant(customer, restaurant, Some(rider))
                .is_err()
        );
        assert!(
            rider_user
                .require_order_participant(customer, restaurant, None)
                .is_err()
        );
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn prop_jwt_round_trip_any_uuid_and_role(
            bytes in any::<[u8; 16]>(),
            role_idx in 0usize..4,
            ttl in 60usize..86_400,
        ) {
            let role = [Role::Customer, Role::Restaurant, Role::Rider, Role::Admin][role_idx];
            let id = Uuid::from_bytes(bytes);
            let now = unix_now_secs();
            let token = issue_token_with_ttl(id, role, SECRET, now, ttl).unwrap();
            let claims = verify_token(&token, SECRET).unwrap();
            prop_assert_eq!(claims.sub, id);
            prop_assert_eq!(claims.role, role);
            prop_assert_eq!(claims.iat, now);
            prop_assert_eq!(claims.exp, now + ttl);
        }

        #[test]
        fn prop_verify_never_panics_on_arbitrary_strings(input in "\\PC{0,256}") {
            // Arbitrary fuzzed inputs must cleanly return Err (never panic).
            prop_assert!(verify_token(&input, SECRET).is_err());
        }

        #[test]
        fn prop_oversized_tokens_always_rejected(len in (MAX_TOKEN_BYTES + 1)..=(MAX_TOKEN_BYTES + 256)) {
            let huge = "a".repeat(len);
            prop_assert!(verify_token(&huge, SECRET).is_err());
        }

        #[test]
        fn prop_header_and_query_extractors_never_panic(input in "\\PC{0,160}") {
            let _ = extract_token_from_header(&input);
            let _ = extract_token_from_query(Some(&input));
        }
    }
}
