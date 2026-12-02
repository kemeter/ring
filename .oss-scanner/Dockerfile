# Build environment for Anthropic's OSS Scanner. Network access is available
# only while this image builds; everything an agent needs afterwards (crates,
# dashboard assets, toolchain components) must be fetched here.
FROM oven/bun:1-debian AS bun

FROM rust:1.99.0-bookworm

ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates clang git pkg-config protobuf-compiler \
    && rm -rf /var/lib/apt/lists/*

COPY --from=bun /usr/local/bin/bun /usr/local/bin/bun

COPY . /src
WORKDIR /src

# rust-toolchain.toml pins the version and its components: install them now.
RUN rustup show active-toolchain

# The server embeds the dashboard build (rust-embed), so it must exist to compile.
RUN cd dashboard && bun install --frozen-lockfile && bun run build

ENV RUSTFLAGS="-C force-frame-pointers=yes" \
    RING_SECRET_KEY=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=

RUN cargo fetch --locked
ENV CARGO_NET_OFFLINE=true

RUN cargo build --locked --workspace --all-targets

# Tests that drive a Docker daemon fail without one: do not abort the build on them.
RUN cargo test --locked --workspace || echo "WARNING: cargo test reported failures"
