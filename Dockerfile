# syntax=docker/dockerfile:1
# A static musl build (with mimalloc) on distroless/static, as non-root.
#   docker build -t loop .
#   docker run -v loop-data:/data loop                  # Unix socket only
# To publish HTTP, listen on all interfaces, which needs a token:
#   docker run -v loop-data:/data -v ./loop.toml:/etc/loop/loop.toml:ro \
#     -e LOOP_HTTP_LISTEN=0.0.0.0:7170 -p 127.0.0.1:7170:7170 loop
# Docker's default seccomp profile blocks io_uring: loop then logs a warning
# and uses std I/O (storage.io_uring is off by default anyway).

FROM lukemathwalker/cargo-chef:latest-rust-alpine AS chef
RUN apk add --no-cache build-base
WORKDIR /src

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
COPY --from=planner /src/recipe.json recipe.json
# Dependencies only: cached until Cargo.lock changes.
RUN cargo chef cook --release --locked --features loop-cli/mimalloc --recipe-path recipe.json
COPY . .
RUN cargo build --release --locked -p loop-cli --features loop-cli/mimalloc \
    && strip target/release/loop \
    && mkdir /data

FROM gcr.io/distroless/static-debian12:nonroot
COPY --from=builder /src/target/release/loop /loop
COPY --from=builder --chown=65532:65532 /data /data
# Data and the socket in the volume; /etc/loop/loop.toml is read if mounted.
ENV LOOP_SERVER_DATA_DIR=/data
VOLUME /data
EXPOSE 7170 6380
USER nonroot
HEALTHCHECK --interval=10s --timeout=3s --start-period=30s CMD ["/loop", "health"]
ENTRYPOINT ["/loop"]
CMD ["serve"]
