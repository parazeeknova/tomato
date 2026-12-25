set shell := ["bash", "-euo", "pipefail", "-c"]
set dotenv-load := false

# Load layered env files: process env > .env > .env.development
load_env := 'set -a; [ -f .env.development ] && source .env.development; [ -f .env ] && source .env; set +a'

# List available recipes
default:
    @just --list

# Install cached git hooks (core.hooksPath = .githooks) and warm binary cache
setup_hooks:
    ./scripts/install_hooks.sh

# Show current version, next commit version, and hook cache status
hook_status:
    ./.githooks/run_hook status

# Preview the next auto-incremented version without modifying files
bump_dry:
    ./.githooks/run_hook bump --dry-run

# Manually bump the repo version across VERSION, Cargo.toml, and Cargo.lock
bump:
    ./.githooks/run_hook bump

# Format Rust sources with nightly rustfmt
fmt:
    cargo fmt --all

# Check Rust formatting without modifying files
fmt_check:
    cargo fmt --all -- --check

# Format TOML manifests and config files with taplo
toml_fmt:
    taplo fmt

# Check TOML formatting with taplo
toml_check:
    taplo fmt --check

# Run strict Clippy across all workspace targets
clippy:
    cargo clippy --workspace --all-targets -- -D warnings

# Run strict Clippy including optional features (e.g. otel)
clippy_all:
    cargo clippy --workspace --all-targets --all-features -- -D warnings

# Run fast unit tests (uses cargo-nextest when installed)
test_unit:
    @if command -v cargo-nextest >/dev/null 2>&1; then \
        cargo nextest run --workspace --profile unit; \
    else \
        cargo test --workspace --lib --bins; \
    fi

# Run containerized integration tests (Postgres 19 + Redis 8.6 via Testcontainers)
test_integration:
    @if command -v cargo-nextest >/dev/null 2>&1; then \
        cargo nextest run --workspace --profile integration; \
    else \
        cargo test --workspace --test integration; \
    fi

# Run all tests (unit + integration)
test: test_unit test_integration

# Full verification gate (format + clippy + unit + integration tests)
check: fmt_check clippy_all test

# Security & supply-chain checks
deny:
    cargo deny check

audit:
    cargo audit

machete:
    cargo machete

# Alias for `just run`
alias dev := run

# Start Postgres 19 + Redis 8.6 dev containers and wait until healthy
dev_up:
    docker compose up -d --wait postgres redis

# Start full local stack (Postgres 19 + Redis 8.6 + API)
dev_stack:
    docker compose up --build

# Stop dev containers
dev_down:
    docker compose down

# Tail dev container logs
dev_logs:
    docker compose logs -f

# Run SQLx migrations against dev Postgres 19
migrate:
    @{{load_env}}; sqlx migrate run

# Prepare offline SQLx metadata (.sqlx/) for Docker builds
sqlx_prepare:
    @{{load_env}}; cargo sqlx prepare --workspace

# Auto-start local Postgres 19 + Redis 8.6 if needed, run embedded migrations, and start the API server
run:
    #!/usr/bin/env bash
    set -euo pipefail
    {{load_env}}

    port_open() {
        (exec 3<>"/dev/tcp/127.0.0.1/$1") >/dev/null 2>&1
    }

    is_local_url() {
        [[ "$1" =~ (@|://)(127\.0\.0\.1|localhost)([:/]|$) ]]
    }

    app_port="${PORT:-8080}"
    if port_open "$app_port"; then
        echo "error: port ${app_port} is already in use (stop the running tomato_server or run 'just dev_down' first)" >&2
        exit 1
    fi

    missing_services=()
    if is_local_url "${DATABASE_URL:-}" && ! port_open "${POSTGRES_PORT:-5432}"; then
        missing_services+=("postgres")
    fi
    if is_local_url "${REDIS_URL:-}" && ! port_open "${REDIS_PORT:-6379}"; then
        missing_services+=("redis")
    fi

    if (( ${#missing_services[@]} > 0 )); then
        echo "starting local dependencies: ${missing_services[*]}"
        docker compose up -d --wait "${missing_services[@]}"
    fi

    exec cargo run --bin tomato_server

# Build cross-platform release artifacts via cargo-forge
forge_build:
    cargo forge build

# Run the concurrency simulator
sim *args:
    cargo run --release --bin simulate -- {{args}}
