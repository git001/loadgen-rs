# === Builder Stage ===
FROM docker.io/library/rust:1.100-bookworm AS builder

LABEL org.opencontainers.image.source=https://github.com/git001/loadgen-rs
LABEL org.opencontainers.image.description="Load generator written in Rust"
LABEL org.opencontainers.image.licenses="AGPL-3.0"

WORKDIR /build
# Portable by default: the published image runs on any CPU of its
# architecture. For a local image tuned to the build host:
#   podman build --build-arg RUSTFLAGS="-C target-cpu=native" ...
ARG RUSTFLAGS=""
ARG CARGO_FEATURES=""
ENV RUSTFLAGS="${RUSTFLAGS}"
COPY Cargo.toml Cargo.lock ./
COPY crates/loadgen-ffi/Cargo.toml crates/loadgen-ffi/Cargo.toml
COPY src/ src/
COPY crates/loadgen-ffi/src/ crates/loadgen-ffi/src/

RUN cargo build --release && \
    strip target/release/loadgen-rs

# === Runtime Stage ===
FROM docker.io/library/debian:bookworm-slim

LABEL org.opencontainers.image.source=https://github.com/git001/loadgen-rs
LABEL org.opencontainers.image.description="Load generator written in Rust"
LABEL org.opencontainers.image.licenses="AGPL-3.0"

RUN apt-get update && \
    apt-get install -y --no-install-recommends \
        bash \
        ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# Copy loadgen-rs binary
COPY --from=builder /build/target/release/loadgen-rs /usr/local/bin/loadgen-rs

ENTRYPOINT ["loadgen-rs"]
CMD ["--help"]

# Build:
#   podman build -t loadgen-rs -f Containerfile .
#
# Run:
#   podman run --rm --network host --cap-add=SYS_ADMIN --security-opt seccomp=unconfined \
#     loadgen-rs -n 1000 -c 10 -t 4 --h1 http://target:8080/

