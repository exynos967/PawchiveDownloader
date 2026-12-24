# syntax=docker/dockerfile:1.7

# =============================================================================
# Stage 1: Build headless Rust CLI (no Tauri, GTK, WebKitGTK, or Node.js)
# =============================================================================
FROM rust:1-slim-bookworm AS builder

WORKDIR /app/src-tauri

RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config \
    gcc \
    libc6-dev \
    && rm -rf /var/lib/apt/lists/*

COPY src-tauri/Cargo.toml src-tauri/Cargo.lock src-tauri/build.rs ./
COPY src-tauri/src ./src

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/app/src-tauri/target \
    cargo build --release --locked --no-default-features --features cli --bin pawchive-cli \
    && cp /app/src-tauri/target/release/pawchive-cli /usr/local/bin/pawchive-cli

# =============================================================================
# Stage 2: Minimal runtime image (~45 MB)
# =============================================================================
FROM debian:bookworm-slim AS runtime

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    tzdata \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /data /downloads

COPY --from=builder /usr/local/bin/pawchive-cli /usr/local/bin/pawchive-cli

ENV PAWCHIVE_DATA_DIR=/data \
    PAWCHIVE_DOWNLOAD_DIR=/downloads \
    PAWCHIVE_WEB_HOST=0.0.0.0 \
    PAWCHIVE_WEB_PORT=8080 \
    TZ=Asia/Shanghai

EXPOSE 8080
VOLUME ["/data", "/downloads"]
WORKDIR /downloads

ENTRYPOINT ["pawchive-cli"]
CMD ["web"]
