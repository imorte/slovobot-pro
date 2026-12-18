# syntax=docker/dockerfile:1.7

FROM rust:1-trixie@sha256:df62ac7989cb1de3fe91497ed50fdb5148534baafcb75bdabef0a5f7b965f7a2 AS builder

ARG TARGETARCH
WORKDIR /build

# Build tools (for static musl libwebp-sys, aws-lc-sys, mimalloc), cargo-auditable (embeds dependency
# SBOM into the ELF binary), and curated fonts copied selectively into Distroless static-debian13.
# hadolint ignore=DL3008
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        build-essential \
        cargo-auditable \
        clang \
        cmake \
        fonts-dejavu-core \
        fonts-noto-core \
        musl-dev \
        musl-tools \
        pkg-config \
    && rm -rf /var/lib/apt/lists/* \
    && TARGET_TRIPLE="$(uname -m)-unknown-linux-musl" \
    && rustup target add "${TARGET_TRIPLE}" \
    && mkdir -p /out/fonts /out/var/lib/slovobot/cache \
    && cp \
        /usr/share/fonts/truetype/noto/NotoSans-Regular.ttf \
        /usr/share/fonts/truetype/noto/NotoSans-Bold.ttf \
        /usr/share/fonts/truetype/noto/NotoSans-Italic.ttf \
        /usr/share/fonts/truetype/noto/NotoSans-BoldItalic.ttf \
        /usr/share/fonts/truetype/noto/NotoSansSymbols-Regular.ttf \
        /usr/share/fonts/truetype/noto/NotoSansSymbols2-Regular.ttf \
        /usr/share/fonts/truetype/noto/NotoSansMath-Regular.ttf \
        /usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf \
        /usr/share/fonts/truetype/dejavu/DejaVuSansMono-Bold.ttf \
        /usr/share/fonts/truetype/dejavu/DejaVuSansMono-Oblique.ttf \
        /usr/share/fonts/truetype/dejavu/DejaVuSansMono-BoldOblique.ttf \
        /out/fonts/

# Cache dependency compilation separately from application source
COPY Cargo.toml Cargo.lock ./
COPY crates/tg-raw/Cargo.toml crates/tg-raw/Cargo.toml
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,id=slovobot-musl-target-${TARGETARCH},target=/build/target,sharing=locked \
    TARGET_TRIPLE="$(uname -m)-unknown-linux-musl" \
    && mkdir -p src migrations tests crates/tg-raw/src \
    && printf 'fn main() {}\n' > src/main.rs \
    && printf '' > src/lib.rs \
    && printf '' > crates/tg-raw/src/lib.rs \
    && touch tests/postgres_integration.rs tests/quote_renderer.rs tests/telegram_e2e.rs \
    && CC=musl-gcc \
       CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=musl-gcc \
       CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=musl-gcc \
       RUSTFLAGS="-C target-feature=+crt-static" \
       cargo auditable build --release --locked --target "${TARGET_TRIPLE}" \
    && rm -rf src crates/tg-raw/src

COPY CHANGELOG.md ./
COPY assets ./assets
COPY migrations ./migrations
COPY webapp ./webapp
COPY crates ./crates
COPY src ./src

# Touch source files so cargo rebuilds the crate after dependency prebuild, then copy binary out of cache mount
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,id=slovobot-musl-target-${TARGETARCH},target=/build/target,sharing=locked \
    TARGET_TRIPLE="$(uname -m)-unknown-linux-musl" \
    && touch src/lib.rs src/main.rs crates/tg-raw/src/lib.rs \
    && CC=musl-gcc \
       CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=musl-gcc \
       CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=musl-gcc \
       RUSTFLAGS="-C target-feature=+crt-static" \
       cargo auditable build --release --locked --target "${TARGET_TRIPLE}" --bin slovobot-pro \
    && cp "/build/target/${TARGET_TRIPLE}/release/slovobot-pro" /out/slovobot-pro

FROM gcr.io/distroless/static-debian13:nonroot@sha256:8ce6dd87e9823c5b48dcfb2c8604714ccb351ce59607327bcc4957448da279b5 AS runtime

LABEL org.opencontainers.image.source="https://github.com/websanya/slovobot-pro" \
      org.opencontainers.image.description="Rust Telegram bot combining Slovobot analytics, reputation, toxic mechanics, anti-profanity, jokes, media pools, and native QuotLy quote rendering" \
      org.opencontainers.image.licenses="MIT"

COPY --from=builder --chown=10001:10001 /out/var/lib/slovobot /var/lib/slovobot
COPY --from=builder /out/fonts /usr/share/fonts/slovobot
COPY --from=builder --chmod=0755 /out/slovobot-pro /usr/local/bin/slovobot-pro

ENV CACHE_DIR=/var/lib/slovobot/cache \
    FONT_DIR=/usr/share/fonts/slovobot \
    LOG_FORMAT=json \
    METRICS_BIND=127.0.0.1:9095

USER 10001:10001
WORKDIR /var/lib/slovobot

HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD ["/usr/local/bin/slovobot-pro", "--healthcheck"]

ENTRYPOINT ["/usr/local/bin/slovobot-pro"]
