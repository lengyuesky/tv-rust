FROM --platform=$BUILDPLATFORM node:22-bookworm-slim AS web
WORKDIR /web
COPY web/package.json web/package-lock.json ./
RUN npm ci
COPY web/ ./
RUN npm run build

FROM scratch AS web-output
COPY --from=web /web/dist/ /

FROM rust:1.99-slim-bookworm AS workspace
ARG TARGETARCH
RUN test "$(dpkg --print-architecture)" = "$TARGETARCH" \
    && apt-get update && apt-get install -y --no-install-recommends build-essential cmake pkg-config ca-certificates && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY crates/tv-plugin-proto/Cargo.toml crates/tv-plugin-proto/
COPY crates/tv-plugin-sdk/Cargo.toml crates/tv-plugin-sdk/
COPY plugins/sources/lunatv/Cargo.toml plugins/sources/lunatv/
COPY plugins/services/fntv/Cargo.toml plugins/services/fntv/
# Cargo 解析锁文件需要所有成员的清单与目标。宿主和插件分别缓存各自的依赖。
RUN set -eu; \
    for member in . crates/* plugins/*/*; do \
        mkdir -p "$member/src"; \
        touch "$member/src/lib.rs"; \
    done; \
    for member in . plugins/*/*; do printf 'fn main() {}\n' > "$member/src/main.rs"; done
ARG CARGO_BUILD_JOBS

FROM workspace AS plugin-dependencies
RUN cargo build --release --locked --workspace --exclude tv-rust --bins \
    && cargo clean --release --package tv-plugin-proto --package tv-plugin-sdk \
        --package tv-plugin-lunatv --package tv-plugin-fntv

FROM plugin-dependencies AS plugin-build
COPY crates/ ./crates/
COPY plugins/ ./plugins/
RUN cargo build --release --locked --workspace --exclude tv-rust --bins

FROM scratch AS plugin-binaries
COPY --from=plugin-build /app/target/release/tv-plugin-lunatv /app/target/release/tv-plugin-fntv /

FROM workspace AS host-dependencies
RUN cargo build --release --locked --package tv-rust --bin tv-rust \
    && cargo clean --release --package tv-rust --package tv-plugin-proto

FROM host-dependencies AS build
COPY crates/tv-plugin-proto/ ./crates/tv-plugin-proto/
COPY migrations/ ./migrations/
COPY src/ ./src/
ARG TV_BUILD_REVISION=development
RUN TV_BUILD_REVISION="$TV_BUILD_REVISION" cargo build --release --locked --package tv-rust --bin tv-rust

FROM debian:bookworm-slim AS runtime
ARG TARGETARCH
RUN test "$(dpkg --print-architecture)" = "$TARGETARCH" \
    && apt-get update && apt-get install -y --no-install-recommends ca-certificates ffmpeg curl \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 tv && useradd --uid 10001 --gid tv --no-create-home tv \
    && mkdir -p /data /app/web && chown tv:tv /data
COPY --from=build /app/target/release/tv-rust /usr/local/bin/tv-rust
COPY --from=web-output / /app/web/
COPY LICENSE /usr/share/doc/tv-rust/LICENSE
USER tv
WORKDIR /app
ENV TV_DATA_DIR=/data TV_WEB_DIR=/app/web TV_BIND=0.0.0.0:3000 RUST_LOG=tv_rust=info
EXPOSE 3000
VOLUME ["/data"]
HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 CMD curl --fail --silent http://127.0.0.1:3000/api/health || exit 1
ENTRYPOINT ["/usr/local/bin/tv-rust"]
