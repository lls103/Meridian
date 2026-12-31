# Multi-stage build for Meridian Rust MCP Server
FROM rust:1.85-bookworm AS builder

WORKDIR /build
COPY server/Cargo.toml server/Cargo.lock ./
COPY server/src ./src
RUN cargo build --release

FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    git \
    ca-certificates \
    curl \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY --from=builder /build/target/release/kb-mcp-rs /usr/local/bin/meridian-server

ENV KB_CONFIG=/app/repos.yaml \
    KB_DATA_DIR=/app/data \
    KB_HOST=0.0.0.0 \
    KB_PORT=8765 \
    RUST_LOG=info

EXPOSE 8765

HEALTHCHECK --interval=30s --timeout=3s --start-period=5s \
  CMD curl -fsS http://127.0.0.1:8765/health || exit 1

ENTRYPOINT ["/usr/local/bin/meridian-server"]
CMD ["--config", "/app/repos.yaml", "--transport", "http"]
