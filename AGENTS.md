<p align="left">
  <img src=".github/assets/tomato_header.svg" alt="Tomato Live — Real-time order dispatch" width="372">
</p>

# AGENTS.md

> **Docs:** [README](.github/README.md) · [Architecture](docs/architecture.md) · [Master Spec](docs/context.md) · **Engineering Rules**

Strict engineering standards for all code written in this repository. Follow every rule without exception.

## 1. Repository Layout

```text
├── .github/
│   ├── README.md               # Main repository landing page
│   └── workflows/
│       ├── ci.yml              # Parallel cached PR/dev CI checks
│       └── publish_image.yml   # GHCR container build & push on merge to main
├── docs/
│   ├── architecture.md         # Architecture, locking, dispatch, SSE, ETA
│   └── context.md              # Master build specification & test matrix
├── Cargo.toml                  # Workspace manifest + pinned latest deps + strict [workspace.lints]
├── VERSION                     # Current repo version (auto-bumped per commit)
├── rust-toolchain.toml         # Pinned nightly channel + required components
├── rustfmt.toml                # Nightly formatting rules (style_edition = "2024")
├── clippy.toml                 # Strict Clippy thresholds and lint configuration
├── deny.toml                   # cargo-deny license, advisory, and ban policy
├── taplo.toml                  # TOML formatting & lint rules
├── bacon.toml                  # Background dev watcher configuration
├── forge.toml                  # cargo-forge cross-platform release config
├── flake.nix                   # Nix flake dev shell (rust-overlay nightly + tools)
├── justfile                    # Task runner (`just check`, `just test`, `just sim`, `just dev_up`)
├── compose.yaml                # postgres:19-alpine, redis:8.6-alpine, api dev container
├── Dockerfile                  # cargo-chef + SQLX_OFFLINE=true
├── .env.development            # Committed safe local dev defaults
├── .env.example                # Template for gitignored local `.env` overrides
├── .envrc                      # direnv (`use flake` + layered dotenv loading)
├── .cargo/config.toml          # Fast linker config (wild/mold) + cargo aliases
├── .config/nextest.toml        # cargo-nextest profiles
├── .githooks/                  # Cached Rust git hooks (`pre-commit`, `commit-msg`)
├── scripts/install_hooks.sh    # Configures `core.hooksPath` and warms hook binary cache
├── migrations/                 # Plain SQLx migrations (constraints live here)
├── tools/
│   └── repo_hooks/             # Rust CLI & unit tests for cached hooks + auto-versioning
├── src/
│   ├── main.rs                 # Entrypoint, graceful shutdown, task supervision
│   ├── lib.rs                  # Router builder (shared with integration tests)
│   ├── config.rs               # Typed layered env config (process > .env > .env.development)
│   ├── error.rs                # Unified AppError -> JSON envelope IntoResponse
│   ├── telemetry.rs            # Colored dev / JSON prod logs, sysinfo metrics, /metrics, OTel OTLP
│   ├── auth/                   # JWT issue/verify, Role enum, AuthUser extractor
│   ├── eval/                   # POST /api/eval/actors (gated by ENABLE_EVAL_HOOKS)
│   ├── orders/                 # State machine, idempotency, CRUD routes
│   ├── payments/               # Raw-body HMAC webhook + dedupe
│   ├── locations/              # Redis GEO/heartbeat pipeline + offline sweeper
│   ├── dispatch/               # Streams worker, ZSET timeout sweeper, batching, surge
│   ├── tracking/               # SSE handler, PSUBSCRIBE multiplexer, ETA calculator
│   ├── support/                # Grounded Meta Muse Ember 1.1 agent + delay classifier
│   ├── middleware/             # Redis Lua actor-keyed rate limiter
│   └── bin/
│       └── simulate.rs         # 100-rider / 300-order concurrency simulator
└── tests/
    └── integration/            # Testcontainers PG19 + Redis 8.6 test suite
```

## 2. Rust & Clippy Discipline

- Nightly Rust toolchain (pinned in `rust-toolchain.toml`), Edition **2024**. Zero `unsafe` code (`unsafe_code = "forbid"`).
- **Zero panics in production paths:** `unwrap()`, `expect()`, `panic!()`, `todo!()`, `unimplemented!()`, `dbg!()`, `println!()`, `eprintln!()` are all `deny` in `Cargo.toml`. Propagate errors with `?` into `AppError`.
- Never swallow errors silently. Log with `tracing::error!` / `tracing::warn!` with structured fields (`order_id = %id`, `rider_id = %rider_id`).
- Keep functions small, cohesive, and single-purpose. No speculative abstractions or unused traits.

## 3. Axum 0.8 & OpenAPI Rules

- Use Axum 0.8 path parameter syntax: `/{id}`, `/{id}/offers/{offer_id}/accept` (never `/:id`).
- Register all routes via `utoipa_axum::router::OpenApiRouter` and annotate handlers with `#[utoipa::path(...)]` and DTOs with `#[derive(ToSchema)]` so `/docs` (Scalar) never drifts from live routes.
- Webhook handler (`POST /api/payments/webhook`) **must** extract `body: axum::body::Bytes` and verify HMAC-SHA256 over the raw bytes before `serde_json::from_slice`.
- All errors must serialize as:
  `{"error": {"code": "<SCREAMING_SNAKE_CASE>", "message": "<human readable>", "details": {...}}}`.

## 4. PostgreSQL 19 & SQLx Rules

- Use `sqlx` raw SQL (`query!` / `query_as!` or `query` / `query_as` with explicit types). Never introduce SeaORM or Diesel.
- Whenever schema or queries change, run `cargo sqlx prepare` so `.sqlx/` stays valid for `SQLX_OFFLINE=true` Docker builds.
- **Lock ordering is sacred:** Any transaction touching multiple core tables must lock in order `dispatch_offers` → `orders` → `riders`.
- **Never** write rider GPS pings to PostgreSQL.
- Put concurrency invariants (`CHECK`, partial `UNIQUE INDEX`) in SQL migrations, not just application code.

## 5. Redis 8.6 Rules

- **Coordinate order:** `GEOADD` and `GEOSEARCH` take **`longitude` first, `latitude` second**. Always double-check argument order.
- Pipeline multi-command operations (`GEOADD` + `ZADD` + `HSET`) into a single network round-trip.
- Never open a new Redis `SUBSCRIBE` connection per SSE client. All SSE clients subscribe to the shared in-memory `DashMap<Uuid, broadcast::Sender<TrackingEvent>>` fed by one `PSUBSCRIBE` task.

## 6. Non-Negotiable Contract Invariants

Do not alter these shapes, paths, or defaults:
1. `POST /api/eval/actors` body: `{"riders": n, "restaurants": n, "customers": n, "near": {"lat", "lng"}, "rider_capacity": 2}` → response: `{"riders": [{"id", "token", "capacity"}], "restaurants": [{"id", "token"}], "customers": [{"id", "token"}]}`.
2. `GET /api/riders/{id}/offers` → response: `{"offers": [{"offer_id", "order_id"}]}` (only `PENDING` and `expires_at > NOW()`).
3. `POST /api/payments/webhook` body: `{"id", "type": "payment.succeeded", "data": {"order_id", "amount"}}`, header: `X-Signature: t=<unix seconds>,v1=<hex HMAC-SHA256(secret, "<t>.<raw body>")>`, default secret `whsec_aiopen_r2_test`.
4. Order responses always include top-level `id`, `status`, and `total`.
5. OpenAPI docs served at `/docs`.

## 7. Commit Message Format

Every commit message **must** follow this exact format:

```text
<type>[<SCOPE>]: <short imperative summary>
```

- **`<type>`** (lowercase): `feat`, `fix`, `chore`, `docs`, `refactor`, `test`, `perf`, `ci`, `build`, `style`, `revert`
- **`<SCOPE>`** (`UPPERCASE` letters, digits, `_`, or `-`): e.g. `BOOTSTRAP`, `INIT`, `AUTH`, `ORDERS`, `PAYMENTS`, `DISPATCH`, `TRACKING`, `SUPPORT`, `HOOKS`, `NIX`, `DOCKER`, `LINT`, `DEPS`, `AGENTS`, `DB`, `ENV`
- **Examples:**
  - `chore[BOOTSTRAP]: add workspace lint and formatter config`
  - `fix[AUTH]: reject expired jwt bearer tokens`
  - `feat[INIT]: scaffold axum router and health endpoint`
  - `docs[AGENTS]: document commit format and hook workflow`

Enforced automatically by `.githooks/commit-msg` (implemented in `tools/repo_hooks`).

## 8. File Naming Conventions

- All project files and directories **must** use `snake_case` (e.g., `test_helpers.rs`, `install_hooks.sh`, `repo_hooks`, `smoke_test.rs`).
- Universal ecosystem/standard filenames are exempt: `Cargo.toml`, `Cargo.lock`, `Dockerfile`, `LICENSE`, `VERSION`, `README.md`, `AGENTS.md`, `ARCHITECTURE.md`, `CONTEXT.md`, `flake.nix`, `flake.lock`, `justfile`, `rust-toolchain.toml`, `rustfmt.toml`, `clippy.toml`, `deny.toml`, `taplo.toml`, `bacon.toml`, `forge.toml`, `compose.yaml`, `.gitignore`, `.envrc`, `.env.development`, `.env.example`, `.env`, `.config/nextest.toml`, `.cargo/config.toml`, `.githooks/pre-commit`, `.githooks/commit-msg`.
- Enforced automatically on staged files by `.githooks/pre-commit`.

## 9. Cached Git Hooks & Automatic Versioning

Install once per clone:
```bash
./scripts/install_hooks.sh
# or: just setup_hooks
```

- `.githooks/run_hook` caches the compiled `repo_hooks` release binary under `.git/tomato_hooks_cache/bin/` keyed by SHA-256 of `tools/repo_hooks/` sources and the active `rustc` version. Rebuilds only when hook sources or toolchain change.
- **Content-cached checks** (`.git/tomato_hooks_cache/`): skips redundant `cargo clippy` / `cargo test` when the exact staged content fingerprint + toolchain already passed.
- **On `pre-commit`:**
  1. Validates `snake_case` naming for newly added/renamed files.
  2. Runs cached formatting (`cargo fmt --all -- --check`), strict Clippy (`-D warnings`), and unit tests for modified crates.
  3. Automatically bumps the repository version in base-10 rollover order (`0.0.1` → `0.0.2` → ... → `0.0.9` → `0.1.0` → ... → `0.9.9` → `1.0.0`) across `VERSION`, `Cargo.toml` (`[workspace.package].version`), and `Cargo.lock` (local crate entries only), then stages them into the same commit.
  4. Skips double-bumping if the staged version is already ahead of `HEAD` (e.g., retrying after a rejected commit message).
  5. Bypass bump only when explicitly needed via `TOMATO_SKIP_VERSION_BUMP=1`.
- **On `commit-msg`:** Validates `<type>[<SCOPE>]: <description>` format (allows git-generated `Merge ` / `Revert ` commits if needed).

## 10. Layered Environment Configuration

Instead of per-developer manual `.env` setup or Node-style `cross-env`, Tomato Live uses deterministic layered loading via `dotenvy` (and mirrors it in `.envrc` and `justfile`):

1. **Process environment variables** (highest priority — CI / Docker / shell overrides)
2. **`.env`** (gitignored — optional personal/secret overrides, e.g. `LLM_API_KEY`)
3. **`.env.development`** (committed — safe local dev defaults for Postgres 19, Redis 8.6, JWT secret, webhook secret, ports)
4. **Typed code defaults** in `src/config.rs` (lowest priority)

## 11. Modern Rust Tooling

- **Fast linking:** `.cargo/config.toml` prefers `wild` (fallback `mold` / default) on Linux.
- **Caching:** `sccache` supported automatically when available in `PATH` or Nix shell.
- **Tasks:** `just` (`justfile`) for all standard workflows (`just check`, `just test`, `just dev_up`, `just setup_hooks`, `just bump`).
- **Testing:** `cargo-nextest` (`.config/nextest.toml`) + `testcontainers` (`postgres:19-alpine`, `redis:8.6-alpine`).
- **Continuous feedback:** `bacon` (`bacon.toml`).
- **Supply chain & hygiene:** `cargo-deny` (`deny.toml`), `cargo-audit`, `cargo-machete`, `cargo-llvm-cov`, `taplo` (`taplo.toml`).
- **Cross-platform release builds:** `forge-release` (`forge.toml`) + `cargo-chef` multi-stage `Dockerfile`.

## 12. Verification Gate

Before declaring any task complete, run:
```bash
just check
```
Which executes:
1. `cargo fmt --all -- --check`
2. `cargo clippy --workspace --all-targets --all-features -- -D warnings`
3. `cargo nextest run` (or `cargo test --workspace`)

## 13. Observability & AI Model Standards

- **Dev logs:** Default to colored `pretty` logs (`LOG_FORMAT=pretty`) in development/test and structured JSON (`LOG_FORMAT=json`) in production (`LOG_FORMAT=compact` also supported).
- **Runtime metrics:** Supervised `sysinfo` task samples process CPU %, RSS/virtual memory, system memory, and uptime every 5s (logging a snapshot every `METRICS_LOG_INTERVAL_SECS` seconds when `> 0`), exposed at `GET /metrics` alongside HTTP request count, latency histogram, and in-flight gauge.
- **OpenTelemetry:** Build with `--features otel` and set `OTEL_EXPORTER_OTLP_ENDPOINT` to export OTLP gRPC traces & metrics (`0.33.1`). Providers are gracefully flushed on shutdown via `TelemetryGuard::shutdown()`.
- **AI Support Model:** Defaults to **Meta Muse Ember 1.1** (`muse-ember-1.1`). Always preserve the deterministic ops delay classifier and fallback renderer when `LLM_API_KEY` is unset or upstream fails.

## 14. Branching, CI & Container Registry

- All ongoing development happens on **`dev`** and merges into **`main`** via Pull Request (`main` should be protected against direct pushes).
- [`.github/workflows/ci.yml`](.github/workflows/ci.yml) runs 5 parallel, cached, non-overlapping jobs on PRs to `main` and pushes to `dev`: `static_checks`, `clippy`, `test_unit`, `test_integration`, and `security`.
- [`.github/workflows/publish_image.yml`](.github/workflows/publish_image.yml) builds and publishes `ghcr.io/parazeeknova/tomato` (`v<VERSION>`, `sha-<short>`, `latest`) on merges to `main` using Buildx GHA layer caching.

<p align="center">
  <img src=".github/assets/tomato_footer.svg" alt="Tomato Live" width="100%">
</p>
