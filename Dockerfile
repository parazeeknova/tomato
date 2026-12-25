# syntax=docker/dockerfile:1.7

FROM lukemathwalker/cargo-chef:latest-rust-bookworm AS chef
RUN rustup toolchain install nightly-2026-12-23 --profile minimal \
    && rustup default nightly-2026-12-23
WORKDIR /app

FROM chef AS planner
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY templates ./templates
COPY static ./static
COPY .github/assets/tomato_icon.svg ./.github/assets/tomato_icon.svg
COPY tools ./tools
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
ARG SQLX_OFFLINE=true
ENV SQLX_OFFLINE=${SQLX_OFFLINE}

RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config libssl-dev cmake clang \
    && rm -rf /var/lib/apt/lists/*

COPY --from=planner /app/recipe.json recipe.json
RUN cargo chef cook --release --recipe-path recipe.json

COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY src ./src
COPY templates ./templates
COPY static ./static
COPY .github/assets/tomato_icon.svg ./.github/assets/tomato_icon.svg
COPY migrations ./migrations
COPY tools ./tools
# Uncomment once `.sqlx/` is generated via `just sqlx_prepare`:
# COPY .sqlx ./.sqlx

RUN cargo build --release --bin tomato_server --locked

FROM debian:bookworm-slim AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --create-home tomato

USER tomato
WORKDIR /app
COPY --from=builder /app/target/release/tomato_server /usr/local/bin/tomato_server

ENV HOST=0.0.0.0 \
    PORT=8080

EXPOSE 8080
HEALTHCHECK --interval=10s --timeout=3s --start-period=10s --retries=5 \
    CMD curl -fsS "http://127.0.0.1:${PORT}/health" || exit 1

ENTRYPOINT ["/usr/local/bin/tomato_server"]
