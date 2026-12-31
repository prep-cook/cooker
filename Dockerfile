# syntax=docker/dockerfile:1

# Every check and the image are stages of this file, so `docker buildx build --target <stage> .`
# runs the same gate locally and in CI (.github/workflows/ci.yml):
#
#   dashboard     the dashboard package that dashboard.lock pins, checked and unpacked
#   notices       the licenses of the shipped Rust, C, dashboard and catalog inputs
#   requirements  the requirements check (REQUIREMENTS.md) and its tests
#   fmt-clippy    fmt and clippy over all targets, plus a check of the login harness
#   crate-deps    the crate dependency directions and the duplicate crate versions
#   rust-size     the Rust file and function length caps
#   scripts       actionlint and the script tests
#   check         all of the above
#   test          the workspace tests with no network; SHARD and SHARDS split them
#   release-binary  export the same binary as the runtime image
#   runtime       the image (the default target)
#
# The size and idle gates are not part of this build: ci.yml runs bench/gate.sh on the
# image's binary, against bench/budgets.txt.
#
# A failing gate fails its RUN, and so the build. Each heredoc names bash and sets -euo pipefail
# itself: podman runs a heredoc without a shebang under /bin/sh, ignoring SHELL. On small machines pass
# --build-arg BUILD_JOBS=1; it limits the cargo jobs of the fmt-clippy, test and build stages.

# The toolchain, pinned by version and digest: the size, idle and heap budgets are exact
# numbers from one compiler and std. Bumping Rust means re-measuring
# them.
FROM rust:1.99.0-bookworm@sha256:114c7a4425406451c2866b6aafe69fe29b1b298832db1277d411ac73c82d04d6 AS base
SHELL ["/bin/bash", "-euo", "pipefail", "-c"]
# BoringSSL needs cmake, clang and perl; bindgen needs libclang. The gates use Python.
RUN apt-get update \
 && apt-get install -y --no-install-recommends cmake clang libclang-dev perl python3 \
 && rm -rf /var/lib/apt/lists/*
RUN rustup component add rustfmt clippy \
 && rm -rf "$CARGO_HOME/registry"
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

# A local copy of the dashboard package, for a build that cannot download it: pass
# --build-context dashboard-archive=<directory that holds the archive>. It passes the same checks.
FROM scratch AS dashboard-archive

# The pinned dashboard package in /src/dashboard. tools/dashboard.py fails this stage, and every
# stage that embeds the dashboard, unless the package is exactly the one in dashboard.lock.
FROM base AS dashboard
COPY --chown=builder:builder dashboard.lock ./
COPY --chown=builder:builder tools/dashboard.py tools/
COPY --chown=builder:builder api/openapi.json api/
RUN --mount=type=bind,from=dashboard-archive,target=/tmp/archive <<'EOF'
#!/bin/bash
set -euo pipefail
shopt -s nullglob
archives=(/tmp/archive/*.tar.gz)
python3 -I tools/dashboard.py ${archives:+--archive "${archives[0]}"}
EOF

# The Cargo manifests and lockfiles, and an empty file for each crate root cargo looks
# for, so the fetch below reruns only when one of them changes. bench/stream is a
# separate workspace that no stage builds yet.
FROM base AS manifests
RUN --mount=type=bind,target=/tmp/tree <<'EOF'
#!/bin/bash
set -euo pipefail
shopt -s nullglob
cd /tmp/tree
for f in Cargo.toml Cargo.lock crates/*/Cargo.toml tools/login-harness/Cargo.{toml,lock}; do
  install -D -m 0644 "$f" "/home/builder/manifests/$f"
done
for f in crates/*/src/{lib,main}.rs tools/login-harness/src/main.rs; do
  install -D -m 0644 /dev/null "/home/builder/manifests/$f"
done
EOF

# Every crate the stages below build with, in this layer rather than a cache mount, so a
# runner that restores this layer finds them and builds offline.
FROM base AS fetch
COPY --from=manifests --chown=builder:builder /home/builder/manifests/ ./
RUN cargo fetch --locked \
 && cargo fetch --locked --manifest-path tools/login-harness/Cargo.toml

# The tree over the empty crate roots above. Cargo unpacks the fetched crates into
# registry/src, a cache mount in each stage below, so the unpacked sources stay out of the
# layers. No debug info in test builds: panic messages keep their file and line.
FROM fetch AS source
COPY --chown=builder:builder . .
COPY --from=dashboard --chown=builder:builder /src/dashboard dashboard
# Every binary and test below needs the real dashboard: ck-server's build script fails without.
ENV CARGO_NET_OFFLINE=true CARGO_PROFILE_TEST_DEBUG=0 CK_DASHBOARD_REQUIRED=1

# Only the test stage needs nextest, so a failed install reddens no other gate.
FROM base AS nextest-tool
RUN cargo install --locked --root /home/builder/tools --version 0.9.148 cargo-nextest

# Tool versions are in .github/ci/pins.env. Without --features cli, cargo-about installs no
# binary and still exits 0.
FROM base AS notices-tool
COPY .github/ci/pins.env /tmp/pins.env
RUN . /tmp/pins.env \
 && cargo install --locked --root /home/builder/tools --version "$CARGO_ABOUT_VERSION" --features cli cargo-about

FROM source AS notices
COPY --from=notices-tool /home/builder/tools/bin/cargo-about /usr/local/bin/cargo-about
RUN --network=none sh .github/scripts/test-gate-tools.sh notices \
 && python3 -I tools/third-party-notices.py --check

# REQUIREMENTS.md against the rule files and the tree (scripts/check-requirements.py), and the
# check's own tests. It reads files only, so it needs Python and the tree and nothing else.
# A Due date can pass with no change to the tree, so CI_COMMIT keeps a cached pass from
# standing in for a later commit's.
FROM python:3.13.18-slim-bookworm@sha256:a5a7017efc5969e00ae2b91c8eb0631049a569652aa4ffc4501769049ae45c72 AS requirements
ARG CI_COMMIT=
WORKDIR /src
COPY . .
USER nobody
RUN echo "commit ${CI_COMMIT:-local}" \
 && python3 -I scripts/test_check_requirements.py \
 && python3 -I scripts/check-requirements.py \
 && touch /tmp/requirements-ok

FROM source AS fmt-clippy
ARG BUILD_JOBS
RUN --network=none \
    --mount=type=cache,id=cooker-cargo-src-check,target=/usr/local/cargo/registry/src,uid=1000,gid=1000 \
    --mount=type=cache,id=cooker-target-check,target=/src/target,uid=1000,gid=1000 <<'EOF'
#!/bin/bash
set -euo pipefail
sh .github/scripts/test-gate-tools.sh rust
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked --features ck-server/media-relay,cooker/pprof ${BUILD_JOBS:+--jobs "$BUILD_JOBS"} -- -D warnings
cargo check --locked --manifest-path tools/login-harness/Cargo.toml --target-dir target ${BUILD_JOBS:+--jobs "$BUILD_JOBS"}
touch /tmp/fmt-clippy-ok
EOF

# `gate.sh deps` runs cargo tree, which unpacks the fetched crates: into a cache mount of
# this stage's own, so the sources stay out of its layers.
FROM fetch AS crate-deps
COPY --chown=builder:builder . .
RUN --network=none \
    --mount=type=cache,id=cooker-cargo-src-deps,target=/usr/local/cargo/registry/src,uid=1000,gid=1000 \
    python3 -I tools/check-crate-deps.py \
 && CARGO_NET_OFFLINE=true bash bench/gate.sh deps x86_64-unknown-linux-gnu \
 && touch /tmp/crate-deps-ok

FROM base AS rust-size
COPY --chown=builder:builder . .
RUN --network=none python3 -I tools/check-rust-size.py && touch /tmp/rust-size-ok

# actionlint runs shellcheck. Its version and checksums are in .github/ci/pins.env.
FROM base AS scripts
USER root
COPY .github/ci/pins.env /tmp/pins.env
ARG TARGETARCH
RUN apt-get update \
 && apt-get install -y --no-install-recommends shellcheck \
 && rm -rf /var/lib/apt/lists/* \
 && . /tmp/pins.env \
 && sha="ACTIONLINT_SHA256_${TARGETARCH^^}" \
 && archive="actionlint_${ACTIONLINT_VERSION}_linux_${TARGETARCH}.tar.gz" \
 && curl -fsSL --retry 3 -o "/tmp/$archive" "https://github.com/rhysd/actionlint/releases/download/v${ACTIONLINT_VERSION}/$archive" \
 && echo "${!sha}  /tmp/$archive" | sha256sum -c - \
 && tar -xzf "/tmp/$archive" -C /usr/local/bin actionlint \
 && rm "/tmp/$archive"
USER builder
COPY --chown=builder:builder . .
RUN --network=none <<'EOF'
#!/bin/bash
set -euo pipefail
# Every workflow by name: without .git in the context, actionlint finds no project.
actionlint .github/workflows/*.yml
sh .github/scripts/test-gate-tools.sh lint
python3 -I -m unittest discover -s tools -p 'test_*.py'
python3 -I -m unittest discover -s .github/scripts -p 'test_*.py'
touch /tmp/scripts-ok
EOF

# Every gate above in one local command; CI builds them one by one.
FROM base AS check
COPY --from=notices /src/THIRD-PARTY-NOTICES /tmp/
COPY --from=requirements /tmp/requirements-ok /tmp/
COPY --from=fmt-clippy /tmp/fmt-clippy-ok /tmp/
COPY --from=crate-deps /tmp/crate-deps-ok /tmp/
COPY --from=rust-size /tmp/rust-size-ok /tmp/
COPY --from=scripts /tmp/scripts-ok /tmp/

# The workspace tests with no network: a test that tries to reach a real provider fails
# instead of sending anything. Nextest assigns each test to one of SHARDS shards by a hash of
# its name (.config/nextest.toml sets the exclusive tests); the last shard also runs the doc
# tests and the stream gate's self-test. CK_TEST_NO_SKIP turns a skipped media relay IPv6
# test into a failure. /tmp is a tmpfs: the ck-stream pool tests check page prefaulting and reclamation, which hold on tmpfs
# (the runtime's pool directory, see below) and not on every filesystem a builder's storage
# sits on. The observation tests need a private /data/observations on a mount of its own that is
# not a tmpfs (crates/ck-server/src/observability/capture/retention.rs): a cache mount per shard,
# emptied first. /home/builder/out holds the list and counts the test-report stage exports for
# .github/scripts/test-counts.py. CI_COMMIT changes on every commit, so a cached run cannot
# stand in for a new commit's.
FROM source AS test
ARG SHARD=1 SHARDS=1 CI_COMMIT= TEST_THREADS BUILD_JOBS
ENV CK_TEST_NO_SKIP=1
COPY --from=nextest-tool /home/builder/tools/bin/cargo-nextest /usr/local/bin/
RUN --network=none \
    --mount=type=tmpfs,target=/tmp \
    --mount=type=cache,id=cooker-data-test-${SHARD},target=/data,uid=1000,gid=1000,sharing=locked \
    --mount=type=cache,id=cooker-cargo-src-test,target=/usr/local/cargo/registry/src,uid=1000,gid=1000 \
    --mount=type=cache,id=cooker-target-test,target=/src/target,uid=1000,gid=1000 <<'EOF'
#!/bin/bash
set -euo pipefail
echo "commit ${CI_COMMIT:-local}, shard $SHARD of $SHARDS"
out=/home/builder/out && mkdir -p "$out"
rm -rf /data/observations && mkdir -m 0700 /data/observations
# The stream pool's default directory; every server a test starts opens it.
mkdir -m 0700 /tmp/xdg && export XDG_RUNTIME_DIR=/tmp/xdg
features="--features ck-server/media-relay,cooker/pprof"
partition="--partition hash:$SHARD/$SHARDS"
jobs=${BUILD_JOBS:+--build-jobs $BUILD_JOBS}
threads=${TEST_THREADS:+--test-threads $TEST_THREADS}
cargo nextest run --workspace --locked $features --profile ci $partition $jobs $threads 2>&1 | tee "$out/test.log"
cargo nextest list --workspace --locked $features --profile ci $partition --message-format json > "$out/nextest-list.json"
if [ "$SHARD" = "$SHARDS" ]; then
  sh .github/scripts/test-gate-tools.sh tests
  # The release build omits pprof. Check its closed debug port without rebuilding the workspace suite.
  cargo test --locked -p cooker --lib --features ck-server/media-relay ${BUILD_JOBS:+--jobs "$BUILD_JOBS"} \
    tests::debug_listener::serve_respects_the_pprof_feature -- --exact 2>&1 | tee "$out/no-pprof.log"
  grep -q "^test result: ok\. 1 passed" "$out/no-pprof.log"
  cargo test --workspace --doc --locked $features 2>&1 | tee -a "$out/test.log"
  python3 -I bench/stream/gate.py --self-test 2>&1 | tee -a "$out/test.log"
fi
python3 .github/scripts/test-counts.py shard "$SHARD" "$out/nextest-list.json" "$out/test.log" > "$out/counts-$SHARD.json"
cat "$out/counts-$SHARD.json"
EOF

FROM scratch AS test-report
COPY --from=test /home/builder/out/ /

FROM source AS build
ARG BUILD_JOBS
ARG CK_COMMIT CK_BUILD_DATE
RUN --mount=type=cache,id=cooker-cargo-src-release,target=/usr/local/cargo/registry/src,uid=1000,gid=1000 \
    --mount=type=cache,id=cooker-target-release,target=/src/target,uid=1000,gid=1000 <<'EOF'
#!/bin/bash
set -euo pipefail
cargo build --release --locked -p cooker --features ck-server/media-relay ${BUILD_JOBS:+--jobs "$BUILD_JOBS"}
install -D -m 0755 target/release/cooker /home/builder/out/cooker
EOF

FROM scratch AS release-binary
COPY --from=build /home/builder/out/cooker /cooker

# The image. The binary links glibc and libstdc++, so a slim Debian base is the smallest image
# that runs it unchanged.
FROM debian:bookworm-slim@sha256:734a72b3d6142a71993b4bc580ca01d8ca687f77a2c422d96a961d3376b179bc AS runtime
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && groupadd --system --gid 10001 cooker \
 && useradd --system --uid 10001 --gid 10001 --home-dir /data --shell /usr/sbin/nologin cooker \
 && mkdir -p /data/observations /run/cooker-runtime \
 && chown cooker:cooker /data /data/observations /run/cooker-runtime \
 && chmod 0700 /data/observations /run/cooker-runtime
COPY --from=release-binary /cooker /usr/local/bin/cooker
COPY LICENSE LICENSE-MIT NOTICE /usr/share/doc/cooker/
COPY --from=notices --chmod=0644 /src/THIRD-PARTY-NOTICES /usr/share/doc/cooker/
USER cooker
# The stream pool opens under $XDG_RUNTIME_DIR/cooker. Mount a tmpfs there so pooled bodies
# stay in memory: --tmpfs /run/cooker-runtime:rw,noexec,nosuid,mode=0700,uid=10001,gid=10001
ENV XDG_RUNTIME_DIR=/run/cooker-runtime
# Published ports reach the container's own interface, not its loopback, so the server listens
# on every interface even without a client key. What reaches it is what `docker run -p` publishes.
ENV CK_LISTEN_ALL=1
WORKDIR /data
ENTRYPOINT ["cooker"]
