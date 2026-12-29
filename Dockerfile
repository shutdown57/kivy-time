# syntax=docker/dockerfile:1
# A static musl build (with mimalloc), as non-root (uid 65532), in two variants:
#   docker build -t kivy-time .                        # distroless/static (default, last stage)
#   docker build --target alpine -t kivy-time:alpine . # Alpine: has a shell and apk, for hooks and debugging
#   docker run -v kivy-time-data:/data kivy-time       # Unix socket only
# To publish HTTP, listen on all interfaces, which needs [[auth.tokens]] in the config
# (see packaging/compose/kivy-time.toml.example):
#   docker run -v kivy-time-data:/data -v ./kivy-time.toml:/etc/kivy-time/kivy-time.toml:ro \
#     -e KIVY_TIME_HTTP_LISTEN=0.0.0.0:7170 -p 127.0.0.1:7170:7170 kivy-time
# Docker's default seccomp profile blocks io_uring: kivy-time then logs a warning
# and uses std I/O (storage.io_uring is off by default anyway).
# Base images are pinned by digest; Dependabot (.github/dependabot.yml) bumps them.

FROM lukemathwalker/cargo-chef:0.1.79-rust-1.100.1-alpine3.25@sha256:efb07d69acd25ca09e810564f4c402d4383683337e95685c49ae118626995d8e AS chef
RUN apk add --no-cache build-base \
    && cargo install --locked cargo-auditable@0.7.8
WORKDIR /src

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
COPY --from=planner /src/recipe.json recipe.json
# Dependencies only: cached until Cargo.lock changes.
RUN cargo chef cook --release --locked --features kivy-time-cli/mimalloc --recipe-path recipe.json
COPY . .
# auditable: records the crate list in the binary, so scans and the SBOM see it.
RUN cargo auditable build --release --locked -p kivy-time-cli --features kivy-time-cli/mimalloc \
    && strip target/release/kivy-time \
    && mkdir /data

FROM alpine:3.25@sha256:deacde40308b959536d03736c06b3d40e090189155a25fe244ec5c606cf9dc2e AS alpine
# apk upgrade: security fixes land before the next base-image digest does.
# ca-certificates: HTTPS webhooks verify against the system roots. No tzdata
# needed: the binary bundles the tz database.
RUN apk upgrade --no-cache \
    && apk add --no-cache ca-certificates \
    && addgroup -S -g 65532 nonroot \
    && adduser -S -D -H -u 65532 -G nonroot -h /data nonroot \
    && install -d -o 65532 -g 65532 /data
COPY --from=builder /src/target/release/kivy-time /usr/local/bin/kivy-time
LABEL org.opencontainers.image.title="kivy-time" \
      org.opencontainers.image.description="Temporal key/value database: keys map to times, with schedules and due-time events" \
      org.opencontainers.image.source="https://github.com/shutdown57/kivy-time" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0"
ENV KIVY_TIME_SERVER_DATA_DIR=/data
VOLUME /data
EXPOSE 7170 6380
USER 65532:65532
HEALTHCHECK --interval=10s --timeout=3s --start-period=30s CMD ["kivy-time", "health"]
ENTRYPOINT ["kivy-time"]
CMD ["serve"]

FROM gcr.io/distroless/static-debian13:nonroot@sha256:8ce6dd87e9823c5b48dcfb2c8604714ccb351ce59607327bcc4957448da279b5 AS distroless
COPY --from=builder /src/target/release/kivy-time /usr/local/bin/kivy-time
COPY --from=builder --chown=65532:65532 /data /data
LABEL org.opencontainers.image.title="kivy-time" \
      org.opencontainers.image.description="Temporal key/value database: keys map to times, with schedules and due-time events" \
      org.opencontainers.image.source="https://github.com/shutdown57/kivy-time" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0"
# Data and the socket in the volume; /etc/kivy-time/kivy-time.toml is read if mounted.
ENV KIVY_TIME_SERVER_DATA_DIR=/data
VOLUME /data
EXPOSE 7170 6380
USER nonroot
HEALTHCHECK --interval=10s --timeout=3s --start-period=30s CMD ["kivy-time", "health"]
ENTRYPOINT ["kivy-time"]
CMD ["serve"]
