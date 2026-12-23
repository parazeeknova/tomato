use std::env;
use std::path::Path;

use thiserror::Error;

/// Default HMAC-SHA256 webhook secret documented in `AGENTS.md`.
pub const DEFAULT_PAYMENT_WEBHOOK_SECRET: &str = "whsec_aiopen_r2_test";

/// Typed runtime configuration loaded via layered environment precedence:
///
/// 1. Existing process environment variables (highest priority)
/// 2. `.env` (gitignored local secret overrides)
/// 3. `.env.development` (committed local dev defaults)
/// 4. Typed struct defaults where permitted (lowest priority)
#[derive(Debug, Clone)]
pub struct AppConfig {
    /// PostgreSQL 19 connection string.
    pub database_url: String,
    /// Redis 8.6 connection string.
    pub redis_url: String,
    /// HS256 signing secret for actor JWTs.
    pub jwt_secret: String,
    /// HMAC-SHA256 secret for `POST /api/payments/webhook`.
    pub payment_webhook_secret: String,
    /// Exposes `POST /api/eval/actors` when `true`.
    pub enable_eval_hooks: bool,
    /// Dispatch offer acceptance window in milliseconds.
    pub offer_timeout_ms: u64,
    /// Silence threshold before a rider is marked offline in milliseconds.
    pub rider_offline_ms: u64,
    /// Optional API key for grounded AI support (`/api/support/ask`).
    pub llm_api_key: Option<String>,
    /// Model name used when `llm_api_key` is set.
    pub llm_model: String,
    /// Optional OTLP exporter endpoint for OpenTelemetry traces.
    pub otel_exporter_otlp_endpoint: Option<String>,
    /// HTTP bind host.
    pub host: String,
    /// HTTP bind port.
    pub port: u16,
    /// Active application environment (`development`, `test`, `production`).
    pub app_env: String,
}

/// Errors produced when loading or validating [`AppConfig`].
#[derive(Debug, Error)]
pub enum ConfigError {
    /// A required environment variable was missing or empty.
    #[error("missing required environment variable: {0}")]
    MissingVar(&'static str),
    /// An environment variable failed to parse into the expected type.
    #[error("invalid value for environment variable {key}: {reason}")]
    InvalidVar {
        /// Environment variable name.
        key: &'static str,
        /// Parse failure description.
        reason: String,
    },
}

/// Loads `.env` and `.env.development` without overriding existing process vars.
///
/// Precedence is `process env > .env > .env.development`.
pub fn load_layered_dotenv(base_dir: &Path) {
    let local_env = base_dir.join(".env");
    if local_env.is_file() {
        let _ = dotenvy::from_path(&local_env);
    }

    let app_env = env::var("APP_ENV").unwrap_or_else(|_| "development".to_owned());
    let env_file = base_dir.join(format!(".env.{app_env}"));
    if env_file.is_file() {
        let _ = dotenvy::from_path(&env_file);
    }
}

impl AppConfig {
    /// Loads configuration from the layered environment files in `.` and process env.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if any required variable is missing or malformed.
    pub fn from_env() -> Result<Self, ConfigError> {
        load_layered_dotenv(Path::new("."));
        Self::from_lookup(|key| env::var(key).ok())
    }

    /// Loads configuration using a custom lookup function (ideal for unit tests).
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if any required variable is missing or malformed.
    pub fn from_lookup<F>(get: F) -> Result<Self, ConfigError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let required = |key: &'static str| -> Result<String, ConfigError> {
            get(key)
                .filter(|v| !v.trim().is_empty())
                .ok_or(ConfigError::MissingVar(key))
        };

        let parse_u64 = |key: &'static str, default: u64| -> Result<u64, ConfigError> {
            get(key)
                .filter(|v| !v.trim().is_empty())
                .map_or(Ok(default), |raw| {
                    raw.parse::<u64>().map_err(|err| ConfigError::InvalidVar {
                        key,
                        reason: err.to_string(),
                    })
                })
        };

        let parse_u16 = |key: &'static str, default: u16| -> Result<u16, ConfigError> {
            get(key)
                .filter(|v| !v.trim().is_empty())
                .map_or(Ok(default), |raw| {
                    raw.parse::<u16>().map_err(|err| ConfigError::InvalidVar {
                        key,
                        reason: err.to_string(),
                    })
                })
        };

        let parse_bool = |key: &'static str, default: bool| -> Result<bool, ConfigError> {
            get(key)
                .filter(|v| !v.trim().is_empty())
                .map_or(Ok(default), |raw| match raw.to_ascii_lowercase().as_str() {
                    "true" | "1" | "yes" => Ok(true),
                    "false" | "0" | "no" => Ok(false),
                    _ => Err(ConfigError::InvalidVar {
                        key,
                        reason: format!("expected boolean, got '{raw}'"),
                    }),
                })
        };

        Ok(Self {
            database_url: required("DATABASE_URL")?,
            redis_url: required("REDIS_URL")?,
            jwt_secret: required("JWT_SECRET")?,
            payment_webhook_secret: get("PAYMENT_WEBHOOK_SECRET")
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_PAYMENT_WEBHOOK_SECRET.to_owned()),
            enable_eval_hooks: parse_bool("ENABLE_EVAL_HOOKS", false)?,
            offer_timeout_ms: parse_u64("OFFER_TIMEOUT_MS", 30_000)?,
            rider_offline_ms: parse_u64("RIDER_OFFLINE_MS", 60_000)?,
            llm_api_key: get("LLM_API_KEY").filter(|v| !v.trim().is_empty()),
            llm_model: get("LLM_MODEL")
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| "gemini-2.5-flash".to_owned()),
            otel_exporter_otlp_endpoint: get("OTEL_EXPORTER_OTLP_ENDPOINT")
                .filter(|v| !v.trim().is_empty()),
            host: get("HOST")
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| "0.0.0.0".to_owned()),
            port: parse_u16("PORT", 8080)?,
            app_env: get("APP_ENV")
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| "development".to_owned()),
        })
    }

    /// Returns the `host:port` bind address string.
    #[must_use]
    pub fn bind_addr(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn base_env() -> HashMap<String, String> {
        HashMap::from([
            (
                "DATABASE_URL".to_owned(),
                "postgres://tomato:tomato@localhost:5432/tomato".to_owned(),
            ),
            ("REDIS_URL".to_owned(), "redis://localhost:6379".to_owned()),
            ("JWT_SECRET".to_owned(), "dev-secret".to_owned()),
        ])
    }

    #[test]
    fn loads_defaults_when_optional_vars_absent() -> Result<(), ConfigError> {
        let env = base_env();
        let cfg = AppConfig::from_lookup(|k| env.get(k).cloned())?;
        assert_eq!(cfg.payment_webhook_secret, DEFAULT_PAYMENT_WEBHOOK_SECRET);
        assert!(!cfg.enable_eval_hooks);
        assert_eq!(cfg.offer_timeout_ms, 30_000);
        assert_eq!(cfg.rider_offline_ms, 60_000);
        assert_eq!(cfg.port, 8080);
        assert_eq!(cfg.llm_model, "gemini-2.5-flash");
        assert_eq!(cfg.bind_addr(), "0.0.0.0:8080");
        Ok(())
    }

    #[test]
    fn errors_when_required_var_missing() {
        let err = AppConfig::from_lookup(|_| None);
        assert!(matches!(err, Err(ConfigError::MissingVar("DATABASE_URL"))));
    }

    #[test]
    fn rejects_invalid_boolean_flag() {
        let mut env = base_env();
        env.insert("ENABLE_EVAL_HOOKS".to_owned(), "maybe".to_owned());
        let err = AppConfig::from_lookup(|k| env.get(k).cloned());
        assert!(matches!(
            err,
            Err(ConfigError::InvalidVar {
                key: "ENABLE_EVAL_HOOKS",
                ..
            })
        ));
    }
}
