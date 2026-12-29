# syntax=docker/dockerfile:1

# Multi-stage build for rusty-postgres.
# Build context is filtered by .dockerignore to avoid copying target/tmp/no_rust.
# Build: docker build -t rusty-postgres:local .
# Run:   docker run --rm -p 55433:5432 -v rusty-pgdata:/data rusty-postgres:local

FROM rust:1-bookworm AS builder
WORKDIR /src

# Cache dependency compilation separately from source.
COPY rust-toolchain.toml Cargo.toml Cargo.lock ./
COPY postgresql ./postgresql
# scripts/ contains reference data used by build-time expectations in some workflows;
# not required for binaries but harmless and small.
COPY scripts ./scripts

ENV CARGO_INCREMENTAL=0
RUN cargo build --release -p rusty_server -p rusty_initdb --bins

FROM debian:bookworm-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
RUN useradd --system --user-group --create-home --home-dir /var/lib/postgres postgres
WORKDIR /var/lib/postgres

COPY --from=builder /src/target/release/postgres /usr/local/bin/postgres
COPY --from=builder /src/target/release/initdb /usr/local/bin/initdb

# Initializes data dir on first run, then starts postgres.
COPY docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh
RUN chmod +x /usr/local/bin/docker-entrypoint.sh

ENV PGDATA=/data
VOLUME ["/data"]
EXPOSE 5432
ENTRYPOINT ["/usr/local/bin/docker-entrypoint.sh"]
