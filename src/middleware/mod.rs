//! Redis Lua actor-keyed sliding-window rate limiter middleware.

use axum::extract::{Request, State};
use axum::http::header::HeaderName;
use axum::http::{HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::json;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{extract_token_from_header, extract_token_from_query, verify_token};
use crate::error::AppError;
use crate::locations::now_epoch_ms;

/// Sliding window duration in milliseconds (1 minute).
const WINDOW_MS: i64 = 60_000;

/// Per-rider rate limit for `POST /api/riders/{id}/location`.
pub const LOCATION_LIMIT_PER_MIN: i64 = 120;

/// Per-IP rate limit for `POST /api/auth/login` (prevents repeated demo tenant creation).
pub const LOGIN_LIMIT_PER_MIN: i64 = 20;

/// Per-actor rate limit for `POST /api/support/ask`.
pub const SUPPORT_LIMIT_PER_MIN: i64 = 30;

/// Per-actor rate limit for general API routes.
pub const GENERAL_LIMIT_PER_MIN: i64 = 300;

/// Atomic Redis sliding-window rate limiter.
///
/// Arguments:
/// - `KEYS[1]`: sorted set key
/// - `ARGV[1]`: current epoch milliseconds
/// - `ARGV[2]`: window duration milliseconds
/// - `ARGV[3]`: max allowed requests
/// - `ARGV[4]`: unique member id
///
/// Returns `{ allowed (1|0), remaining, retry_after_secs }`.
const SLIDING_WINDOW_LUA: &str = r"
local key = KEYS[1]
local now = tonumber(ARGV[1])
local window = tonumber(ARGV[2])
local limit = tonumber(ARGV[3])
local member = ARGV[4]

redis.call('ZREMRANGEBYSCORE', key, '-inf', now - window)
local count = redis.call('ZCARD', key)

if count >= limit then
    local oldest = redis.call('ZRANGE', key, 0, 0, 'WITHSCORES')
    local retry_ms = window
    if #oldest >= 2 then
        retry_ms = math.max(1000, window - (now - tonumber(oldest[2])))
    end
    redis.call('PEXPIRE', key, window)
    return {0, 0, math.ceil(retry_ms / 1000)}
end

redis.call('ZADD', key, now, member)
redis.call('PEXPIRE', key, window)
local remaining = math.max(0, limit - count - 1)
return {1, remaining, 0}
";

/// Returns `true` for routes exempt from rate limiting.
#[must_use]
pub fn is_exempt_path(path: &str) -> bool {
    matches!(
        path,
        "/" | "/favicon.ico"
            | "/favicon.svg"
            | "/api/eval/actors"
            | "/api/payments/webhook"
            | "/health"
            | "/docs"
            | "/openapi.json"
            | "/metrics"
            | "/dashboard/stats"
            | "/dashboard/logs"
    ) || path.starts_with("/docs/")
        || path.starts_with("/static/")
}

/// Returns the `(bucket, limit_per_min)` tuple for a request method and path.
#[must_use]
pub fn classify_rate_bucket(method: &Method, path: &str) -> (&'static str, i64) {
    if *method == Method::POST && path.starts_with("/api/riders/") && path.ends_with("/location") {
        ("location", LOCATION_LIMIT_PER_MIN)
    } else if *method == Method::POST && path == "/api/auth/login" {
        ("login", LOGIN_LIMIT_PER_MIN)
    } else if *method == Method::POST && path == "/api/support/ask" {
        ("support", SUPPORT_LIMIT_PER_MIN)
    } else {
        ("api", GENERAL_LIMIT_PER_MIN)
    }
}

const fn is_trusted_proxy(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        std::net::IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local(),
    }
}

/// Extracts the client IP behind a trusted proxy, preferring Cloudflare's `CF-Connecting-IP`
/// (which Cloudflare overwrites on ingress; origin should only accept traffic via Cloudflare/proxy)
/// and falling back to the rightmost valid IP in `X-Forwarded-For` to resist leftmost-header
/// spoofing.
fn extract_forwarded_client_ip(headers: &axum::http::HeaderMap) -> Option<std::net::IpAddr> {
    if let Some(cf_ip) = headers
        .get("cf-connecting-ip")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .and_then(|s| s.parse::<std::net::IpAddr>().ok())
    {
        return Some(cf_ip);
    }

    headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| {
            s.split(',')
                .rev()
                .map(str::trim)
                .find_map(|part| part.parse::<std::net::IpAddr>().ok())
        })
}

fn client_ip_key(req: &Request) -> String {
    let peer_ip = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|ci| ci.0.ip());

    peer_ip.map_or_else(
        || "anon".to_owned(),
        |ip| {
            let forwarded_ip = is_trusted_proxy(ip)
                .then(|| extract_forwarded_client_ip(req.headers()))
                .flatten();
            format!("ip:{}", forwarded_ip.unwrap_or(ip))
        },
    )
}

fn actor_key_and_claims(req: &Request, jwt_secret: &str) -> (String, Option<crate::auth::Claims>) {
    // Match AuthUser anti-smuggling semantics: never fall back to ?token= when Authorization is
    // present.
    let maybe_token = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .map_or_else(
            || extract_token_from_query(req.uri().query()).ok().flatten(),
            |val| {
                val.to_str()
                    .ok()
                    .and_then(|raw| extract_token_from_header(raw).ok())
            },
        );

    if let Some(tok) = maybe_token
        && let Ok(claims) = verify_token(tok, jwt_secret)
    {
        return (format!("actor:{}", claims.sub), Some(claims));
    }

    (client_ip_key(req), None)
}

/// Executes one sliding-window check in Redis.
///
/// # Errors
///
/// Returns [`AppError`] on Redis failure.
pub async fn check_sliding_window(
    redis: &redis::aio::ConnectionManager,
    key: &str,
    limit: i64,
) -> Result<(bool, i64, i64), AppError> {
    static SCRIPT: std::sync::LazyLock<redis::Script> =
        std::sync::LazyLock::new(|| redis::Script::new(SLIDING_WINDOW_LUA));
    let mut conn = redis.clone();
    let member = Uuid::new_v4().to_string();
    let res: Vec<i64> = SCRIPT
        .key(key)
        .arg(now_epoch_ms())
        .arg(WINDOW_MS)
        .arg(limit)
        .arg(member)
        .invoke_async(&mut conn)
        .await?;

    let allowed = res.first().copied().unwrap_or(1) == 1;
    let remaining = res.get(1).copied().unwrap_or(0).max(0);
    let retry_after = res.get(2).copied().unwrap_or(1).max(0);
    Ok((allowed, remaining, retry_after))
}

fn attach_limit_headers(headers: &mut axum::http::HeaderMap, limit: i64, remaining: i64) {
    if let Ok(v) = HeaderValue::from_str(&limit.to_string()) {
        headers.insert(HeaderName::from_static("x-ratelimit-limit"), v);
    }
    if let Ok(v) = HeaderValue::from_str(&remaining.to_string()) {
        headers.insert(HeaderName::from_static("x-ratelimit-remaining"), v);
    }
}

/// Axum middleware enforcing Redis Lua actor-keyed sliding-window rate limits.
pub async fn rate_limit(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    let path = req.uri().path();
    if is_exempt_path(path) {
        return next.run(req).await;
    }

    let (bucket, limit) = classify_rate_bucket(req.method(), path);
    // Login mints a fresh dynamic customer UUID per call, so always key the login bucket by client
    // IP to prevent bypassing the limit by rotating valid demo bearer tokens.
    let actor = if bucket == "login" {
        client_ip_key(&req)
    } else {
        let (key, maybe_claims) = actor_key_and_claims(&req, &state.config.jwt_secret);
        if let Some(claims) = maybe_claims {
            req.extensions_mut().insert(claims);
        }
        key
    };
    let redis_key = format!("rl:{bucket}:{actor}");

    let (allowed, remaining, retry_after) = match check_sliding_window(
        &state.redis,
        &redis_key,
        limit,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(err) => {
            // Fail open on transient Redis issues so core order traffic is not blackholed.
            tracing::warn!(error = %err, key = %redis_key, "rate limiter Redis error; failing open");
            return next.run(req).await;
        },
    };

    if !allowed {
        let mut resp = (
            StatusCode::TOO_MANY_REQUESTS,
            axum::Json(crate::error::ErrorEnvelope {
                error: crate::error::ErrorBody {
                    code: "RATE_LIMITED".to_owned(),
                    message: "Too many requests; please retry shortly".to_owned(),
                    details: json!({ "retry_after_secs": retry_after, "limit": limit }),
                },
            }),
        )
            .into_response();
        let headers = resp.headers_mut();
        attach_limit_headers(headers, limit, 0);
        if let Ok(v) = HeaderValue::from_str(&retry_after.to_string()) {
            headers.insert(HeaderName::from_static("retry-after"), v);
        }
        return resp;
    }

    let mut resp = next.run(req).await;
    attach_limit_headers(resp.headers_mut(), limit, remaining);
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exempt_paths_and_buckets_match_spec() {
        for path in [
            "/",
            "/favicon.ico",
            "/dashboard/stats",
            "/dashboard/logs",
            "/static/dashboard.css",
            "/static/htmx.js",
            "/api/eval/actors",
            "/api/payments/webhook",
            "/health",
            "/docs",
            "/docs/scalar",
            "/openapi.json",
            "/metrics",
        ] {
            assert!(is_exempt_path(path), "expected exempt: {path}");
        }
        assert!(!is_exempt_path("/api/orders"));
        assert!(!is_exempt_path("/api/riders/123/location"));

        assert_eq!(
            classify_rate_bucket(&Method::POST, "/api/riders/abc/location"),
            ("location", LOCATION_LIMIT_PER_MIN)
        );
        assert_eq!(
            classify_rate_bucket(&Method::POST, "/api/auth/login"),
            ("login", LOGIN_LIMIT_PER_MIN)
        );
        assert_eq!(
            classify_rate_bucket(&Method::POST, "/api/support/ask"),
            ("support", SUPPORT_LIMIT_PER_MIN)
        );
        assert_eq!(
            classify_rate_bucket(&Method::GET, "/api/orders"),
            ("api", GENERAL_LIMIT_PER_MIN)
        );
    }

    #[test]
    fn forwarded_ip_prefers_cf_connecting_ip_then_rightmost_xff() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            HeaderName::from_static("x-forwarded-for"),
            HeaderValue::from_static("203.0.113.10, 198.51.100.77"),
        );
        assert_eq!(
            extract_forwarded_client_ip(&headers),
            "198.51.100.77".parse().ok()
        );

        headers.insert(
            HeaderName::from_static("cf-connecting-ip"),
            HeaderValue::from_static("192.0.2.55"),
        );
        assert_eq!(
            extract_forwarded_client_ip(&headers),
            "192.0.2.55".parse().ok()
        );
    }

    #[test]
    fn client_ip_key_ignores_authorization_header() {
        let mut req = Request::builder()
            .method(Method::POST)
            .uri("/api/auth/login")
            .header(axum::http::header::AUTHORIZATION, "Bearer fake.jwt.token")
            .body(axum::body::Body::empty())
            .unwrap();
        let addr: std::net::SocketAddr = "203.0.113.9:4242".parse().unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(addr));
        assert_eq!(client_ip_key(&req), "ip:203.0.113.9");
    }
}
