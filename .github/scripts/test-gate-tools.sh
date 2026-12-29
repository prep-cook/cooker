#!/bin/sh
# Require each tool to reject its own fixture, not merely return an error.
set -eu
root=$(cd "$(dirname "$0")/../.." && pwd)
work=$(mktemp -d) || exit 2
trap 'rm -rf "$work"' EXIT
trap 'exit 2' HUP INT TERM
cd "$work"
rejects() {
    tool=$1; diagnostic=$2; shift 2
    status=0
    "$@" > output 2>&1 || status=$?
    if [ "$status" -eq 126 ] || [ "$status" -eq 127 ]; then
        cat output >&2
        exit 2
    fi
    if [ "$status" -eq 0 ] || ! grep -Fq -- "$diagnostic" output; then
        echo "${tool}: planted violation was not detected" >&2
        cat output >&2
        exit 1
    fi
    echo "${tool}: rejected planted violation"
}

case ${1:-} in
lint)
    cat > fixture.sh <<'FIXTURE'
echo $1
FIXTURE
    rejects shellcheck SC2086 shellcheck -s sh fixture.sh
    cat > workflow.yml <<'YAML'
on: [push]
jobs:
  example:
    runs-on: ubuntu-latest
    steps:
      - run: echo ok
    planted: true
YAML
    rejects actionlint 'unexpected key "planted"' actionlint workflow.yml
    ;;
rust|tests|notices)
    mkdir src
    cat > Cargo.toml <<'TOML'
[package]
name = "gate-fixture"
version = "0.0.0"
edition = "2024"
license = "MIT"
TOML
    case $1 in
    rust)
        printf '%s\n' 'pub fn same(x:i32)->i32{x as i32}' > src/lib.rs
        rejects rustfmt 'Diff in' cargo fmt --all --check
        rejects clippy 'clippy::unnecessary_cast' cargo clippy --offline -- -D warnings
        printf '%s\n' 'pub fn broken() -> u8 { false }' > src/lib.rs
        rejects 'cargo check' 'mismatched types' cargo check --offline
        ;;
    tests)
        cat > src/lib.rs <<'RS'
/// ```
/// assert_eq!(1, 2);
/// ```
pub fn doc_example() {}

#[test]
fn planted_failure() { assert_eq!(1, 2); }
RS
        rejects nextest 'test planted_failure ... FAILED' cargo nextest run --offline
        rejects 'cargo test --doc' 'test result: FAILED' cargo test --offline --doc
        ;;
    notices)
        touch src/lib.rs
        cp "$root/LICENSE-MIT" LICENSE
        cargo generate-lockfile --offline
        printf '%s\n' 'accepted = ["MIT"]' > about.toml
        cargo-about generate --locked --offline --format json --config about.toml > /dev/null
        printf '%s\n' 'accepted = ["Apache-2.0"]' > about.toml
        rejects cargo-about 'MIT' cargo-about generate --locked --offline --format json --config about.toml
        ;;
    esac
    ;;
*)
    echo 'Usage: test-gate-tools.sh lint|rust|tests|notices' >&2
    exit 2
    ;;
esac
