# syntax=docker/dockerfile:1
FROM rust:1.86-alpine AS builder
RUN apk add --no-cache musl-dev
WORKDIR /build

COPY Cargo.toml Cargo.lock* ./
RUN mkdir -p src && echo 'fn main() {}' > src/main.rs \
    && cargo build --release \
    && rm -rf src

COPY src ./src
RUN touch src/main.rs && cargo build --release

FROM alpine:3.21
RUN apk add --no-cache ca-certificates tzdata \
    && addgroup -S appgroup && adduser -S appuser -G appgroup
WORKDIR /app

COPY --from=builder /build/target/release/basic-memory-rust /usr/local/bin/basic-memory-rust
COPY ui /srv/basic-memory-ui

ENV BM_BIND_ADDR=0.0.0.0:48767 \
    BM_KNOWLEDGE_ROOT=/app/data \
    BM_UI_DIR=/srv/basic-memory-ui \
    RUST_LOG=basic_memory_rust=info,warn

EXPOSE 48767
USER appuser
ENTRYPOINT ["/usr/local/bin/basic-memory-rust"]
