# .github/AGENTS.md: CI rules

The root `AGENTS.md` applies. Commands, limits and enforcement gaps live in root `REQUIREMENTS.md`.
Name this file in briefs for gate scripts outside `.github/`, including `scripts/`.

## CI

### Tiers, jobs and gates

Split checks by cost and timing, without one giant run or one job per trivial check.

| Tier | Existing implementation | Coverage |
| --- | --- | --- |
| Pre-commit | Not yet enforced | Read-only changed-file fast checks; adoption is tracked in `REQUIREMENTS.md`. |
| Merge gate | `ci.yml` builds the `Dockerfile` stages `fmt-clippy`, `crate-deps`, `notices`, `rust-size`, `scripts` and `test` (two shards), then builds and smoke-tests the `runtime` image and runs the size and idle budgets on its binary, and builds `requirements` on every run; path selection in `.github/scripts/ci-lanes.py`, `ci-ok`; `changes.yml` supplies `title` | Pushes to `master`, manual runs and `ci:full` reruns select all lanes. |
| Release | `release.yml` runs all CI lanes and verifies both native images against the tag. Before opening the draft, it checks anonymous access, requires a matching clean amd64 build and rehearses deployment. The approved manual run verifies the draft's digest, commit and version before promotion. | Gate self-tests, both image architectures, binary reproducibility and deployment against a mock. Upgrade and rollback require the newest published image to be pullable, configurable and on the same schema. |

Lanes and their rules: `.github/scripts/ci-lanes.py`.

- Keep one job per concern, grouped by area. Use only supported OS/version matrices and caches worth their cost. Duplicate a suite across tiers only for a stated reason. no branch sets required checks for now; `ci-ok` reports the aggregate result.
- Preserve selector failure safety: unknown/unreadable/empty change sets select all lanes. `ci-ok` requires successful selection, success for selected lanes and skips only for unselected lanes. A selector failure runs all lanes and fails the aggregate.
- Adding `ci:full` does not start a run; rerun the workflow. Record skipped suites and run them on the final commit or in the scheduled tier.
- Run a gate's planted-violation self-test in the merge tier when its script changes; release self-tests cover every Enforcement gate.
- Release-only proof includes reproducibility and a deploy rehearsal.
- Write each check as a `Dockerfile` stage, so `docker buildx build --target <stage> .` runs it locally exactly as CI does. A check that needs pull request data (title, labels, history), or the built image on the runner itself (size and idle budgets), runs as a workflow step on the same script.
- Use the same repository scripts locally and in CI. Prefer an existing SHA-pinned action over copying its implementation.
- A check must fail on a planted violation and when it scans no content. Exit 1 means a violation; exit 2 means it could not run. Adapt tool-specific codes explicitly at the gate boundary.
- Fix flakes or quarantine with an owner and a date; never silently retry. Quarantine is the only allowed removal of a check from a gate.
- Keep budgeted builds on the pinned compiler. A compiler or base image bump remeasures size, idle and heap budgets with a dated entry in `bench/budgets.txt`.
