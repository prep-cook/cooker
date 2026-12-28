# Contributing

cooker accepts bug reports, fixes and new tests.

## Before you start

Open an issue before starting a large change, so a maintainer can agree on the approach first.

## Building and testing

You need Rust (stable), `cmake`, `clang` and `perl` for BoringSSL.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked --features ck-server/media-relay -- -D warnings
cargo test --workspace --locked --features ck-server/media-relay
cargo check --locked --manifest-path tools/login-harness/Cargo.toml --target-dir target
```

CI runs every check as a stage of the [`Dockerfile`](Dockerfile). With Docker alone, run the same stages locally: `docker buildx build --target check .` runs format and clippy (`fmt-clippy`), the crate dependency directions (`crate-deps`), notices, the Rust file and function caps (`rust-size`), actionlint and the script tests (`scripts`) and the requirements check (`requirements`), each also a target of its own; `--target test` runs the tests with no network; `--target dashboard` fetches and checks the pinned dashboard package.

cooker builds with Rust 1.89 or newer. Some tests use newer standard library functions, so run them with Rust 1.99, the version in the `Dockerfile`.

The test stage uses [cargo-nextest](https://nexte.st), which runs test binaries in parallel (`cargo nextest run --workspace --locked --features ck-server/media-relay,cooker/pprof --profile ci`; its settings are in `.config/nextest.toml`). The CI profile warns after 60 seconds and ends tests still running after five minutes. The stage then runs the doc tests and the stream gate self-test.

Tests use local mock upstreams only. Do not point a test at a real provider, and do not use a real account or key. Block external network access when you can; CI runs the tests in a network namespace with only a loopback interface. The BoringSSL build and the release link use a lot of memory, so set `CARGO_BUILD_JOBS=2` on a small machine.

Image builds accept `--build-arg CK_COMMIT=<commit-sha>` and `--build-arg CK_BUILD_DATE=<ISO-8601-UTC-date>` for the startup log and management `X-Ck-Commit` and `X-Ck-Build-Date` headers. CI builds use the checked-out commit's SHA and committer time in UTC, so rebuilding a commit keeps its build date. Local `cargo build` needs neither variable; without them it reports `none` and `unknown`.

### Performance budgets

The size and idle gates (`bench/gate.sh`, `bench/budgets.txt`) and the load scripts (`bench/run.sh`, `bench/messages.sh`, `bench/soak.sh`) are run by hand; CI does not gate on them, and the thresholds wait for an owner's decision. The numbers in [REQUIREMENTS.md](REQUIREMENTS.md) were measured on the earlier code base. Run the ignored [request heap budget test](REQUIREMENTS.md#numbers) by hand.

The dashboard lives in [prep-cook/gnocchi](https://github.com/prep-cook/gnocchi). `dashboard.lock` pins the package that cooker embeds, and `python3 -I tools/dashboard.py` downloads, checks and unpacks it into `dashboard/`. To take a new version, change every field of the lock in one pull request; take `sha256` from the release asset and run `gh attestation verify <asset> --repo prep-cook/gnocchi`.

## Changelog fragments

Do not edit `CHANGELOG.md` in a pull request. Add one file named `changes/<branch-slug>.md`. Its first line is `Added`, `Changed`, `Fixed`, `Removed`, `Security` or `Internal`, followed by `- ` bullets that describe the change users see:

```markdown
Fixed

- The relay stops waiting when the upstream request times out.
```

A pull request that touches shipped code needs a new fragment. The shipped paths are `crates/`, `dashboard.lock`, `Dockerfile`, `vendor/`, `Cargo.toml` and `Cargo.lock`. Tests and documentation do not require one. The `Changes` workflow checks the fragment format and this rule; a maintainer can add the `no-changelog` label when no entry is needed.

## Releases

Pushing a tag such as `v<version>` makes [`release.yml`](.github/workflows/release.yml) run CI, push an image candidate to `ghcr.io/prep-cook/cooker` and create a draft GitHub release. A version with a pre-release part, such as an `-alpha` suffix, is marked as a pre-release and does not move `latest`. Publishing needs an owner's approval; then run `gh workflow run release.yml -f tag=v<version>`.

A new GitHub package starts private, so the first release run fails when it pulls the candidate without a login. An owner makes the package public once: open [the package](https://github.com/orgs/prep-cook/packages/container/package/cooker), then Package settings, Change visibility, Public. Then re-run the failed job.

## Pull requests

- Fill in the [pull request template](.github/pull_request_template.md); the first link in the template opens the Chinese version. Name the person who answers for the change. You may use AI to help write the description, but read and verify every line; you answer for it.
- Keep each pull request to one change, with a test that fails without it.
- Sign every commit; the commits are squashed when the pull request merges.
- Request bodies are forwarded byte for byte unless a ported rule rewrites them. Do not re-serialize JSON only to pass it through.
- Never log or forward credentials or client keys to the wrong side.
- Mark a deliberate simplification with a `ponytail:` comment that names its limit and how to lift it.
- CI must pass: the `ci-ok` check requires every lane the change selects (`check`, `test` and `image`) and the requirements check; the title check (`title`) runs beside it. To run every lane, add the `ci:full` label and re-run the CI workflow.
- Development happens on `master`.

## Commits and pull request titles

Pull requests are squash-merged, so the pull request title becomes the commit subject on the target branch and GitHub appends the number, as in `fix(ui): keep Overview tiles whole on a phone (#41)`. The description stays on the pull request; write the reason there.

- Write the title as `type(scope): subject`. Types: `feat`, `fix`, `refactor`, `test`, `style`, `chore`, `docs`, `deps`, `ci` and `release`. Scopes: `cli` (crates/cooker), `server`, `exec`, `stream`, `translate`, `core` (ck-config and ck-utils), `ui` (the pinned dashboard), `docker`, `ci`, `docs`, `deps`, `bench`, `tools` and `release`.
- The subject is an English imperative phrase that starts in lower case, such as `retry a reset Claude stream once`, with no full stop. A first word such as `OAuth` keeps its case.
- The whole title fits in 72 characters.
- Commit subjects follow the same grammar. Each commit stands alone; squash fixups before pushing rather than pushing `fixup!` commits.
- The `Changes` workflow checks the title and reruns when you edit it. Run `python3 -I .github/scripts/pr-title.py '<title>'` locally to run the same check. The type and scope lists live in that script.

## Issues

Search existing issues first, then choose a form: bug report or feature request, each in English and in Simplified Chinese. State your version (`cooker --version`) and how you installed it. Remove keys, tokens and account files from logs and configuration before posting. Ask usage questions through [SUPPORT.md](.github/SUPPORT.md) and report vulnerabilities through [SECURITY.md](SECURITY.md), never in a public issue. Everyone taking part follows the [code of conduct](.github/CODE_OF_CONDUCT.md).

By contributing, you agree that your work is released under the [GNU Affero General Public License, version 3 or later](LICENSE).
