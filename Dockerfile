# syntax=docker/dockerfile:1

# Every check and the image are stages of this file, so `docker buildx build --target <stage> .`
# runs the same gate locally and in CI:
#
#   dashboard     the locked dashboard build and checks
#   notices       the licenses of the shipped Rust, C, dashboard and catalog inputs
#   check         license freshness, size, fmt and clippy
#   test          the workspace tests with no network
#   build         the release binary
#   runtime       the image (the default target)
#
# Adapted from prep-cook/cooker 546ca49d. Requirements, perf (size and idle
# gates) and harness stages, cargo-nextest and actionlint are not yet part of this build.
#
# A failing gate fails its RUN, and so the build. Each heredoc names bash and sets -euo pipefail
# itself: podman runs a heredoc without a shebang under /bin/sh, ignoring SHELL. On small machines pass
# --build-arg BUILD_JOBS=1; it limits the cargo jobs of the check, test and build stages.

# The toolchain, pinned by version and digest: the size, idle and heap budgets that migrate
# with the code are exact numbers from one compiler and std. Bumping Rust means re-measuring
# them.
FROM node:24.22.3-bookworm-slim@sha256:dc26ae92c9fb15cf6b1d63e20f0944b2efe0f115b20e00be48fb23fceb061c54 AS node

FROM rust:1.99.0-bookworm@sha256:114c7a4425406451c2866b6aafe69fe29b1b298832db1277d411ac73c82d04d6 AS base
SHELL ["/bin/bash", "-euo", "pipefail", "-c"]
# BoringSSL needs cmake, clang and perl; bindgen needs libclang. The check stage uses Python.
RUN apt-get update \
 && apt-get install -y --no-install-recommends cmake clang libclang-dev perl python3 \
 && rm -rf /var/lib/apt/lists/*
# The dashboard builds with Node.
COPY --from=node /usr/local/bin/node /usr/local/bin/node
COPY --from=node /usr/local/lib/node_modules /usr/local/lib/node_modules
RUN ln -s ../lib/node_modules/npm/bin/npm-cli.js /usr/local/bin/npm \
 && ln -s ../lib/node_modules/npm/bin/npx-cli.js /usr/local/bin/npx
RUN rustup component add rustfmt clippy
# Tests reach their local servers as `localhost`. BuildKit gives every RUN an /etc/hosts;
# podman gives a `RUN --network=none` step none at all, so the test stage below needs this
# file in the layer. Written in a no-network step, where no mounted /etc/hosts covers it, and
# only when no localhost entry is visible: a builder that mounts its own (BuildKit, possibly
# read-only) keeps it. The entries are Docker's.
RUN --network=none grep -qs localhost /etc/hosts \
 || printf '127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n' > /etc/hosts
# The checks run as an ordinary user: as root, file-permission tests pass for the wrong reason.
RUN useradd --create-home --uid 1000 builder && install -d -o builder -g builder /src
USER builder
WORKDIR /src
ENV CARGO_INCREMENTAL=0 CARGO_TERM_COLOR=always

# The dashboard's packages, in their own layer so a source edit does not reinstall them.
FROM base AS deps
COPY --chown=builder:builder ui/package.json ui/package-lock.json ui/
RUN --mount=type=cache,id=cooker-next-npm,target=/home/builder/.npm,uid=1000,gid=1000 \
    cd ui && npm ci --no-audit --no-fund

# Type check, lint, API and i18n checks, unit tests, build, design and bundle-size gates. The
# API check reads the Rust routes, so the whole tree is copied.
FROM deps AS dashboard
COPY --chown=builder:builder . .
RUN --network=none cd ui && npm run check

# The Cargo manifests and the lock file, and an empty file for each crate root cargo looks
# for, so the fetch below reruns only when one of them changes. From 546ca49d's manifests
# stage, for the members this workspace has (bench/stream is a separate workspace that no
# stage builds yet).
FROM base AS manifests
RUN --mount=type=bind,target=/tmp/tree <<'EOF'
#!/bin/bash
set -euo pipefail
shopt -s nullglob
cd /tmp/tree
for f in Cargo.toml Cargo.lock crates/*/Cargo.toml vendor/gjson/Cargo.toml; do
  install -D -m 0644 "$f" "/home/builder/manifests/$f"
done
for f in crates/*/src/{lib,main}.rs vendor/gjson/src/lib.rs; do
  install -D -m 0644 /dev/null "/home/builder/manifests/$f"
done
EOF

# Every crate the stages below build with, in this layer rather than a cache mount, so a
# runner that restores this layer finds them and builds offline.
FROM base AS fetch
COPY --from=manifests --chown=builder:builder /home/builder/manifests/ ./
RUN cargo fetch --locked

# The tree over the empty crate roots above. Cargo unpacks the fetched crates into
# registry/src, a cache mount in each stage below, so the unpacked sources stay out of the
# layers. No debug info in test builds (546ca49d): panic messages keep their file and line.
FROM fetch AS source
COPY --chown=builder:builder . .
COPY --from=dashboard --chown=builder:builder /src/ui/dist ui/dist
ENV CARGO_NET_OFFLINE=true CARGO_PROFILE_TEST_DEBUG=0

FROM base AS notices-tool
RUN cargo install --locked --root /home/builder/tools --version 0.9.3 --features cli cargo-about

FROM source AS notices
COPY --from=notices-tool /home/builder/tools/bin/cargo-about /usr/local/bin/cargo-about
RUN --network=none --mount=type=bind,from=deps,source=/src/ui/node_modules,target=/src/ui/node_modules,rw \
    python3 -I tools/third-party-notices.py --check

FROM notices AS check
RUN --network=none python3 -I -m unittest discover -s tools -p 'test_*.py' \
 && python3 -I tools/check-rust-size.py
ARG BUILD_JOBS
RUN --mount=type=cache,id=cooker-next-cargo-src-check,target=/usr/local/cargo/registry/src,uid=1000,gid=1000 \
    --mount=type=cache,id=cooker-next-target-check,target=/src/target,uid=1000,gid=1000 <<'EOF'
#!/bin/bash
set -euo pipefail
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked --features ck-server/media-relay ${BUILD_JOBS:+--jobs "$BUILD_JOBS"} -- -D warnings
EOF

# The workspace tests with no network: a test that tries to reach a real provider fails
# instead of sending anything. /tmp is a tmpfs: the ck-stream pool tests check page
# prefaulting and reclamation, which hold on tmpfs (the runtime's pool directory, see below)
# and not on every filesystem a builder's storage sits on.
FROM source AS test
ARG BUILD_JOBS
RUN --network=none \
    --mount=type=tmpfs,target=/tmp \
    --mount=type=cache,id=cooker-next-cargo-src-test,target=/usr/local/cargo/registry/src,uid=1000,gid=1000 \
    --mount=type=cache,id=cooker-next-target-test,target=/src/target,uid=1000,gid=1000 \
    cargo test --workspace --locked --features ck-server/media-relay ${BUILD_JOBS:+--jobs "$BUILD_JOBS"}

FROM source AS build
ARG BUILD_JOBS
RUN --mount=type=cache,id=cooker-next-cargo-src-release,target=/usr/local/cargo/registry/src,uid=1000,gid=1000 \
    --mount=type=cache,id=cooker-next-target-release,target=/src/target,uid=1000,gid=1000 <<'EOF'
#!/bin/bash
set -euo pipefail
cargo build --release --locked -p cooker --features ck-server/media-relay ${BUILD_JOBS:+--jobs "$BUILD_JOBS"}
install -D -m 0755 target/release/cooker /home/builder/out/cooker
EOF

# The image. The binary links glibc and libstdc++, so a slim Debian base is the smallest image
# that runs it unchanged. The packages, users and pool directory are 546ca49d's.
FROM debian:bookworm-slim@sha256:734a72b3d6142a71993b4bc580ca01d8ca687f77a2c422d96a961d3376b179bc AS runtime
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && groupadd --system --gid 10001 cooker \
 && useradd --system --uid 10001 --gid 10001 --home-dir /data --shell /usr/sbin/nologin cooker \
 && mkdir -p /data/observations /run/cooker-runtime \
 && chown cooker:cooker /data /data/observations /run/cooker-runtime \
 && chmod 0700 /data/observations /run/cooker-runtime
COPY --from=build /home/builder/out/cooker /usr/local/bin/cooker
COPY LICENSE LICENSE-MIT NOTICE /usr/share/doc/cooker/
COPY --from=notices --chmod=0644 /src/THIRD-PARTY-NOTICES /usr/share/doc/cooker/
USER cooker
# The stream pool opens under $XDG_RUNTIME_DIR/cooker. Mount a tmpfs there so pooled bodies
# stay in memory: --tmpfs /run/cooker-runtime:rw,noexec,nosuid,mode=0700,uid=10001,gid=10001
ENV XDG_RUNTIME_DIR=/run/cooker-runtime
WORKDIR /data
ENTRYPOINT ["cooker"]
