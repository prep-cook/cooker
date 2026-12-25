#!/usr/bin/env bash
# Latency the proxy adds before the first byte on the Claude route.
#
#   bench/latency.sh <output.jsonl> [harness binary]
#
# Builds crates/ck-server/examples/claude_latency.rs (release) unless a binary is given,
# then runs its API-key path (plain HTTP mock), appending one JSON line per body size and
# concurrency to <output.jsonl>. N, SIZES, CONC and WARMUP pass through to the harness;
# CPUS (default 0-7) pins the whole process. SHORT=1 is a check of the script (N=20,
# two body sizes); its numbers are no result.
#
# A binary measures the proxy it was built from, so another tree's binary measures that
# tree.
#
# Everything runs in a loopback-only network namespace, so nothing can reach a provider;
# without unshare the script refuses to run.
set -euo pipefail

OUT=$(realpath -m "$1")
HERE=$(cd "$(dirname "$0")" && pwd)
BIN=${2:-}
if [[ ${SHORT:-} == 1 ]]; then export N=${N:-20} SIZES=${SIZES:-5000,300000} WARMUP=${WARMUP:-5}; fi
if [[ -z $BIN ]]; then
  cargo build --locked --release -p ck-server --example claude_latency --manifest-path "$HERE/../Cargo.toml"
  BIN=${CARGO_TARGET_DIR:-$HERE/../target}/release/examples/claude_latency
fi
BIN=$(realpath "$BIN")
unshare -rn true 2>/dev/null || { echo "needs unshare -rn (a loopback-only network namespace)" >&2; exit 1; }
mkdir -p "$(dirname "$OUT")"
unshare -rn bash -c 'ip link set lo up && exec taskset -c "$1" "$2" apikey' _ "${CPUS:-0-7}" "$BIN" | tee -a "$OUT"
