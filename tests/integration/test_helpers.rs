use std::sync::Arc;

use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use testcontainers::ImageExt;
use testcontainers::core::ContainerAsync;
use testcontainers::runners::AsyncRunner;
use testcontainers_modules::postgres::Postgres;
use testcontainers_modules::redis::Redis;
use tomato::config::{AppConfig, DEFAULT_PAYMENT_WEBHOOK_SECRET};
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
        let postgres = Postgres::default()
            .with_tag(POSTGRES_TAG)
            .start()
            .await
            .expect("start postgres:19-alpine container");
        let redis = Redis::default()
            .with_tag(REDIS_TAG)
            .start()
            .await
            .expect("start redis:8.6-alpine container");

        let pg_port = postgres
            .get_host_port_ipv4(5432)
            .await
            .expect("postgres port");
        let redis_port = redis.get_host_port_ipv4(6379).await.expect("redis port");

        let database_url = format!("postgres://postgres:postgres@127.0.0.1:{pg_port}/postgres");
        let redis_url = format!("redis://127.0.0.1:{redis_port}");

        let db = PgPoolOptions::new()
            .max_connections(5)
            .connect(&database_url)
            .await
            .expect("connect to postgres:19-alpine");

        sqlx::migrate!("./migrations")
            .run(&db)
            .await
            .expect("apply migrations/0001_init.sql");

        let config = Arc::new(AppConfig {
            database_url: database_url.clone(),
            redis_url: redis_url.clone(),
            jwt_secret: "test_jwt_secret_min_32_bytes_tomato_live".to_owned(),
            payment_webhook_secret: DEFAULT_PAYMENT_WEBHOOK_SECRET.to_owned(),
            enable_eval_hooks: true,
            offer_timeout_ms: 1_000,
            rider_offline_ms: 2_000,
            llm_api_key: None,
            llm_model: "muse-ember-1.1".to_owned(),
            log_format: tomato::config::LogFormat::Compact,
            metrics_log_interval_secs: 0,
            otel_service_name: "tomato-live-test".to_owned(),
            otel_exporter_otlp_endpoint: None,
            host: "127.0.0.1".to_owned(),
            port: 0,
            app_env: "test".to_owned(),
        });

        Self {
            _postgres: postgres,
            _redis: redis,
            db,
            database_url,
            redis_url,
            config,
        }
    }

    /// Builds an Axum router wired to this test context.
    pub(crate) fn router(&self) -> axum::Router {
        build_router(AppState {
            config: Arc::clone(&self.config),
        })
    }
}
