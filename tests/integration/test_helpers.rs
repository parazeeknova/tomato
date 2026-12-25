use std::sync::Arc;

use redis::aio::ConnectionManager;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use testcontainers::ImageExt;
use testcontainers::core::ContainerAsync;
use testcontainers::runners::AsyncRunner;
use testcontainers_modules::postgres::Postgres;
use testcontainers_modules::redis::Redis;
use tomato::config::{
    AppConfig, DEFAULT_DEMO_LOGIN_EMAIL, DEFAULT_DEMO_LOGIN_PASSWORD, DEFAULT_LLM_MODEL,
    DEFAULT_PAYMENT_WEBHOOK_SECRET, LogFormat,
};
use tomato::{AppState, build_router};

/// PostgreSQL image tag used by both dev compose and Testcontainers.
pub(crate) const POSTGRES_TAG: &str = "19-alpine";
/// Redis image tag used by both dev compose and Testcontainers.
pub(crate) const REDIS_TAG: &str = "8.6-alpine";

/// Running Testcontainers stack backing integration tests.
pub(crate) struct TestContext {
    /// Kept alive for the lifetime of the test so Docker does not reap Postgres early.
    pub(crate) _postgres: ContainerAsync<Postgres>,
    /// Kept alive for the lifetime of the test so Docker does not reap Redis early.
    pub(crate) _redis: ContainerAsync<Redis>,
    /// Connected PostgreSQL 19 pool with migrations applied.
    pub(crate) db: PgPool,
    /// Multiplexed Redis 8.6 connection manager.
    pub(crate) redis: ConnectionManager,
    /// PostgreSQL 19 connection URL.
    #[allow(dead_code)]
    pub(crate) database_url: String,
    /// Redis 8.6 connection URL.
    pub(crate) redis_url: String,
    /// Typed config pointing at the ephemeral containers.
    pub(crate) config: Arc<AppConfig>,
}

impl TestContext {
    /// Starts isolated `postgres:19-alpine` and `redis:8.6-alpine` containers and runs migrations.
    pub(crate) async fn start() -> Self {
        Self::start_with_eval(true).await
    }

    /// Starts isolated containers with configurable `ENABLE_EVAL_HOOKS`.
    pub(crate) async fn start_with_eval(enable_eval_hooks: bool) -> Self {
        let postgres = Postgres::default()
            .with_tag(POSTGRES_TAG)
            .start()
            .await
            .expect("start postgres:19-alpine container");
        let redis_container = Redis::default()
            .with_tag(REDIS_TAG)
            .start()
            .await
            .expect("start redis:8.6-alpine container");

        let pg_port = postgres
            .get_host_port_ipv4(5432)
            .await
            .expect("postgres port");
        let redis_port = redis_container
            .get_host_port_ipv4(6379)
            .await
            .expect("redis port");

        let database_url = format!("postgres://postgres:postgres@127.0.0.1:{pg_port}/postgres");
        let redis_url = format!("redis://127.0.0.1:{redis_port}");

        let db = PgPoolOptions::new()
            .max_connections(16)
            .connect(&database_url)
            .await
            .expect("connect to postgres:19-alpine");

        sqlx::migrate!("./migrations")
            .run(&db)
            .await
            .expect("apply migrations/0001_init.sql");

        let redis_client = redis::Client::open(redis_url.as_str()).expect("open redis client");
        let redis = ConnectionManager::new(redis_client)
            .await
            .expect("connect redis connection manager");

        let config = Arc::new(AppConfig {
            database_url: database_url.clone(),
            redis_url: redis_url.clone(),
            jwt_secret: "test_jwt_secret_min_32_bytes_tomato_live".to_owned(),
            payment_webhook_secret: DEFAULT_PAYMENT_WEBHOOK_SECRET.to_owned(),
            enable_eval_hooks,
            demo_login_enabled: enable_eval_hooks,
            demo_login_email: DEFAULT_DEMO_LOGIN_EMAIL.to_owned(),
            demo_login_password: DEFAULT_DEMO_LOGIN_PASSWORD.to_owned(),
            offer_timeout_ms: 1_000,
            rider_offline_ms: 2_000,
            llm_api_key: None,
            llm_model: DEFAULT_LLM_MODEL.to_owned(),
            log_format: LogFormat::Compact,
            metrics_log_interval_secs: 0,
            otel_service_name: "tomato-live-test".to_owned(),
            otel_exporter_otlp_endpoint: None,
            host: "127.0.0.1".to_owned(),
            port: 0,
            app_env: "test".to_owned(),
        });

        Self {
            _postgres: postgres,
            _redis: redis_container,
            db,
            redis,
            database_url,
            redis_url,
            config,
        }
    }

    /// Returns a cloned [`AppState`] wired to this context.
    pub(crate) fn state(&self) -> AppState {
        AppState {
            config: Arc::clone(&self.config),
            db: self.db.clone(),
            redis: self.redis.clone(),
            tracking_hub: tomato::tracking::TrackingHub::new(),
            dispatch_wake: Arc::new(tokio::sync::Notify::new()),
            shutdown: tokio_util::sync::CancellationToken::new(),
        }
    }

    /// Returns an [`AppState`] with a custom `ENABLE_EVAL_HOOKS` flag sharing the same containers.
    pub(crate) fn state_with_eval(&self, enable_eval_hooks: bool) -> AppState {
        let mut cfg = (*self.config).clone();
        cfg.enable_eval_hooks = enable_eval_hooks;
        AppState {
            config: Arc::new(cfg),
            db: self.db.clone(),
            redis: self.redis.clone(),
            tracking_hub: tomato::tracking::TrackingHub::new(),
            dispatch_wake: Arc::new(tokio::sync::Notify::new()),
            shutdown: tokio_util::sync::CancellationToken::new(),
        }
    }

    /// Builds an Axum router wired to this test context.
    pub(crate) fn router(&self) -> axum::Router {
        build_router(self.state())
    }
}
