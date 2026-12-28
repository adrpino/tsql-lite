# syntax=docker/dockerfile:1

# Stage 1: cargo-chef base
FROM rust:slim-bookworm AS chef
RUN cargo install cargo-chef --locked
WORKDIR /app

# Stage 2: Recipe planner
FROM chef AS planner
COPY Cargo.toml Cargo.lock ./
COPY crates/ ./crates/
RUN cargo chef prepare --recipe-path recipe.json

# Stage 3: Dependency builder & binary build
FROM chef AS builder
COPY --from=planner /app/recipe.json recipe.json
RUN cargo chef cook --profile dist --locked --package tsql-lite-server --bin tsql-lite-server --recipe-path recipe.json

COPY Cargo.toml Cargo.lock ./
COPY crates/ ./crates/
RUN cargo build --profile dist --locked --package tsql-lite-server --bin tsql-lite-server
RUN mkdir -p /app/data-empty

# Stage 4: Minimal distroless runtime container
FROM gcr.io/distroless/cc-debian12:nonroot AS runtime
WORKDIR /var/lib/tsql-lite

COPY --from=builder /app/target/dist/tsql-lite-server /usr/local/bin/tsql-lite-server
COPY --from=builder --chown=nonroot:nonroot /app/data-empty /var/lib/tsql-lite
VOLUME /var/lib/tsql-lite

ENV HOME=/var/lib/tsql-lite \
    RUST_LOG=info

EXPOSE 1433

LABEL org.opencontainers.image.source="https://github.com/adrpino/tsql-lite" \
      org.opencontainers.image.description="Pure-Rust SQL Server-compatible T-SQL engine and TDS 7.x/8.0 wire server" \
      org.opencontainers.image.licenses="MIT"

HEALTHCHECK --interval=3s --timeout=3s --start-period=5s --retries=20 \
  CMD ["/usr/local/bin/tsql-lite-server", "--healthcheck"]

ENTRYPOINT ["/usr/local/bin/tsql-lite-server", "--host", "0.0.0.0", "--port", "1433", "--data-dir", "/var/lib/tsql-lite", "--tls-gen"]
