ARG RUST_IMAGE=rust:1-alpine

# Stage 1: Statisch gelinktes Rust-Binary bauen (x86-64 baseline -> kompatibel mit pv2 / x86-64-v2).
FROM ${RUST_IMAGE} AS builder
ARG TARGETARCH
WORKDIR /app

RUN apk add --no-cache musl-dev ca-certificates

COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY crates ./crates
RUN --mount=type=cache,id=cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=cargo-git,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,id=cargo-target-scrudb-${TARGETARCH},target=/app/target,sharing=locked \
    HOST=$(rustc -vV | sed -n 's/^host: //p') \
    && CARGO_INCREMENTAL=0 RUSTFLAGS="-C target-feature=+crt-static" \
       cargo build --release --locked --target "$HOST" \
    && cp "target/${HOST}/release/scrudb" /app/scrudb

# Stage 2: Minimales scratch-Image nur mit statischem Binary und CA-Zertifikaten.
FROM scratch AS runner

COPY --from=builder /app/scrudb /scrudb
COPY --from=builder /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt

USER 65532:65532

ENTRYPOINT ["/scrudb"]
