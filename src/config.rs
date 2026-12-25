use std::path::Path;
use std::{env, fmt};

use thiserror::Error;

/// Default HMAC-SHA256 webhook secret documented in `AGENTS.md`.
pub const DEFAULT_PAYMENT_WEBHOOK_SECRET: &str = "whsec_aiopen_r2_test";

/// Default AI support model (Meta Muse Ember 1.1).
pub const DEFAULT_LLM_MODEL: &str = "muse-ember-1.1";

/// Default demo customer email shown on the dashboard chat login form.
pub const DEFAULT_DEMO_LOGIN_EMAIL: &str = "demo@tomato.live";

/// Default demo customer password shown on the dashboard chat login form.
pub const DEFAULT_DEMO_LOGIN_PASSWORD: &str = "tomato-demo-2026";

/// Default OpenTelemetry service name.
pub const DEFAULT_OTEL_SERVICE_NAME: &str = "tomato-live";

/// Log rendering format selected via `LOG_FORMAT` (defaults to `Pretty` in dev/test, `Json` in
/// prod).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    /// Colored multi-line pretty logs with spans, targets, and source locations (best for dev).
    Pretty,
    /// Colored single-line compact logs (good for dense local terminal output).
    Compact,
    /// Structured JSON logs for production log collectors.
    Json,
}

impl LogFormat {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw.to_ascii_lowercase().as_str() {
            "pretty" => Ok(Self::Pretty),
            "compact" => Ok(Self::Compact),
            "json" => Ok(Self::Json),
            _ => Err(format!(
                "expected 'pretty', 'compact', or 'json', got '{raw}'"
            )),
        }
    }
}

/// Typed runtime configuration loaded via layered environment precedence:
///
/// 1. Existing process environment variables (highest priority)
/// 2. `.env` (gitignored local secret overrides)
/// 3. `.env.development` (committed local dev defaults)
/// 4. Typed struct defaults where permitted (lowest priority)
#[derive(Clone)]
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
    /// Exposes `POST /api/auth/login` demo customer sign-in for the dashboard chat when `true`.
    pub demo_login_enabled: bool,
    /// Demo customer login email.
    pub demo_login_email: String,
    /// Demo customer login password.
    pub demo_login_password: String,
    /// Dispatch offer acceptance window in milliseconds.
    pub offer_timeout_ms: u64,
    /// Silence threshold before a rider is marked offline in milliseconds.
    pub rider_offline_ms: u64,
    /// Optional API key for grounded AI support (`/api/support/ask`).
    pub llm_api_key: Option<String>,
    /// Model name used when `llm_api_key` is set (defaults to Meta `muse-ember-1.1`).
    pub llm_model: String,
    /// Log formatting mode (`pretty`, `compact`, or `json`).
    pub log_format: LogFormat,
    /// Interval in seconds for logging CPU/memory/uptime snapshots (`0` disables log snapshots).
    pub metrics_log_interval_secs: u64,
    /// Service name exported to OpenTelemetry resource attributes.
    pub otel_service_name: String,
    /// Optional OTLP exporter endpoint for OpenTelemetry traces and metrics.
    pub otel_exporter_otlp_endpoint: Option<String>,
    /// HTTP bind host.
    pub host: String,
    /// HTTP bind port.
    pub port: u16,
    /// Active application environment (`development`, `test`, `production`).
    pub app_env: String,
}

impl fmt::Debug for AppConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppConfig")
            .field("database_url", &"[REDACTED]")
            .field("redis_url", &"[REDACTED]")
            .field("jwt_secret", &"[REDACTED]")
            .field("payment_webhook_secret", &"[REDACTED]")
            .field("enable_eval_hooks", &self.enable_eval_hooks)
            .field("demo_login_enabled", &self.demo_login_enabled)
            .field("demo_login_email", &self.demo_login_email)
            .field("demo_login_password", &"[REDACTED]")
            .field("offer_timeout_ms", &self.offer_timeout_ms)
            .field("rider_offline_ms", &self.rider_offline_ms)
            .field(
                "llm_api_key",
                &self.llm_api_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field("llm_model", &self.llm_model)
            .field("log_format", &self.log_format)
            .field("metrics_log_interval_secs", &self.metrics_log_interval_secs)
            .field("otel_service_name", &self.otel_service_name)
            .field(
                "otel_exporter_otlp_endpoint",
                &self.otel_exporter_otlp_endpoint,
            )
            .field("host", &self.host)
            .field("port", &self.port)
            .field("app_env", &self.app_env)
            .finish()
    }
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

        let app_env = get("APP_ENV")
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "development".to_owned());

        let default_log_format = if app_env.eq_ignore_ascii_case("production") {
            LogFormat::Json
        } else {
            LogFormat::Pretty
        };

        let log_format = get("LOG_FORMAT").filter(|v| !v.trim().is_empty()).map_or(
            Ok(default_log_format),
            |raw| {
                LogFormat::parse(&raw).map_err(|reason| ConfigError::InvalidVar {
                    key: "LOG_FORMAT",
                    reason,
                })
            },
        )?;

        let default_metrics_interval = u64::from(app_env.eq_ignore_ascii_case("development")) * 30;

        let enable_eval_hooks = parse_bool("ENABLE_EVAL_HOOKS", false)?;
        let demo_login_enabled = parse_bool("DEMO_LOGIN_ENABLED", enable_eval_hooks)?;

        Ok(Self {
            database_url: required("DATABASE_URL")?,
            redis_url: required("REDIS_URL")?,
            jwt_secret: required("JWT_SECRET")?,
            payment_webhook_secret: get("PAYMENT_WEBHOOK_SECRET")
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_PAYMENT_WEBHOOK_SECRET.to_owned()),
            enable_eval_hooks,
            demo_login_enabled,
            demo_login_email: get("DEMO_LOGIN_EMAIL")
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_DEMO_LOGIN_EMAIL.to_owned()),
            demo_login_password: get("DEMO_LOGIN_PASSWORD")
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_DEMO_LOGIN_PASSWORD.to_owned()),
            offer_timeout_ms: parse_u64("OFFER_TIMEOUT_MS", 30_000)?,
            rider_offline_ms: parse_u64("RIDER_OFFLINE_MS", 60_000)?,
            llm_api_key: get("LLM_API_KEY").filter(|v| !v.trim().is_empty()),
            llm_model: get("LLM_MODEL")
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_LLM_MODEL.to_owned()),
            log_format,
            metrics_log_interval_secs: parse_u64(
                "METRICS_LOG_INTERVAL_SECS",
                default_metrics_interval,
            )?,
            otel_service_name: get("OTEL_SERVICE_NAME")
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_OTEL_SERVICE_NAME.to_owned()),
            otel_exporter_otlp_endpoint: get("OTEL_EXPORTER_OTLP_ENDPOINT")
                .filter(|v| !v.trim().is_empty()),
            host: get("HOST")
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| "0.0.0.0".to_owned()),
            port: parse_u16("PORT", 8080)?,
            app_env,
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
        assert_eq!(cfg.llm_model, "muse-ember-1.1");
        assert_eq!(cfg.log_format, LogFormat::Pretty);
        assert_eq!(cfg.metrics_log_interval_secs, 30);
        assert_eq!(cfg.otel_service_name, "tomato-live");
        assert_eq!(cfg.bind_addr(), "0.0.0.0:8080");
        Ok(())
    }

    #[test]
    fn defaults_to_json_logs_in_production() -> Result<(), ConfigError> {
        let mut env = base_env();
        env.insert("APP_ENV".to_owned(), "production".to_owned());
        let cfg = AppConfig::from_lookup(|k| env.get(k).cloned())?;
        assert_eq!(cfg.log_format, LogFormat::Json);
        assert_eq!(cfg.metrics_log_interval_secs, 0);
        Ok(())
    }

    #[test]
    fn errors_when_required_var_missing() {
        let err = AppConfig::from_lookup(|_| None);
        assert!(matches!(err, Err(ConfigError::MissingVar("DATABASE_URL"))));
    }

    #[test]
    fn rejects_invalid_log_format() {
        let mut env = base_env();
        env.insert("LOG_FORMAT".to_owned(), "xml".to_owned());
        let err = AppConfig::from_lookup(|k| env.get(k).cloned());
        assert!(matches!(
            err,
            Err(ConfigError::InvalidVar {
                key: "LOG_FORMAT",
                ..
            })
        ));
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

    #[test]
    fn debug_redacts_all_secrets() -> Result<(), ConfigError> {
        let mut env = base_env();
        env.insert("LLM_API_KEY".to_owned(), "super_secret_llm_key".to_owned());
        env.insert(
            "DEMO_LOGIN_PASSWORD".to_owned(),
            "super_secret_demo_pw".to_owned(),
        );
        let cfg = AppConfig::from_lookup(|k| env.get(k).cloned())?;
        let rendered = format!("{cfg:?}");
        for secret in [
            "super_secret_llm_key",
            "super_secret_demo_pw",
            &cfg.jwt_secret,
            &cfg.payment_webhook_secret,
            &cfg.database_url,
            &cfg.redis_url,
        ] {
            assert!(
                !rendered.contains(secret),
                "secret leaked in Debug output: {rendered}"
            );
        }
        assert!(rendered.contains("[REDACTED]"));
        Ok(())
    }
}
