# Dashboard build input (EXP-6)

Worktree: `/var/tmp/cnx-ui-input` at `b97cbe9edfeb61dacb45ce72b90ace32278e0db2`. Source: prep-cook/cooker `546ca49d`, Git tree `ui/`. No feature, gate, or API changes are in scope.

- [x] Import the exact Git-tracked `ui/` tree with its original files and modes; verify the result against the baseline Git objects without changing the index.
- [x] Install the original npm lockfile in isolation, run `npm run check` under `/var/tmp/netless`, and verify a clean real production `dist` independently if a server dependency blocks the complete check.
- [x] Record artifact and gate results, and identify the existing Docker handoff without introducing placeholder assets or committing generated output.

## Source and locked dependencies

`git -C /var/tmp/cooker-baseline-546ca49d archive --format=tar 546ca49d ui | tar -xf -` imported the existing UI. A `git ls-tree -rz` comparison checked the path set, file bytes (Git blob hashes) and executable bits: 364/364 files, one executable, 1,775,160 source bytes. The baseline UI tree is `1e232dd79a8d162c0bc7ff7537b56d37d36c384d`. No function bodies, fixtures, dependencies, or licenses changed.

`cd ui && /var/tmp/netless timeout 180 taskset -c 0-3 npm ci --offline --no-audit --no-fund --logs-max=0 --update-notifier=false` passed with the existing cache (326 packages, 3 s; no registry access). Local toolchain: Node `v26.13.1`, npm `11.20.0`. The baseline Node `24.22.3` binary/image was not available in the local locations checked. npm reported its own install-script allowlist warning for the two locked Astryx packages; the install exited 0. Lockfile SHA-256: `65865302d468ce6569fe1a6a9654709a3d4fdbd1f30702c9a7bca9d173727818`.

## Validation and artifact

Each run used `cd ui`, `TMPDIR=/dev/shm npm_config_offline=true /var/tmp/netless timeout 120 taskset -c 0-3 npm run <script>`. Logs: `/var/tmp/ui-build-input-work/`.

| Command | Result |
| --- | --- |
| `npm run check` | Exit 2, 20.8 s of the 90 s budget. Type check, lint, i18n, UI rules, Knip, tests, production build, Astryx doctor, and bundle size passed. Only `check:api` failed: `check-api: cannot parse: fn router not found`. |
| `npm run build` from a clean `dist` | Passed, Vite 8.3.6, 3,594 modules, 2.46 s. Two production builds produced byte-identical files. |
| `npm run check:size` | Passed. Gzip: entry JS 336,845/360,000 B, entry CSS 46,089/55,000 B, largest lazy chunk 107,111/120,000 B; JS total 948,682 B and CSS total 54,075 B (report-only). |
| `npm run test` | Passed, 166 tests, zero failures or skips. |

The real built dashboard is `/var/tmp/ui-build-input-work/dist`: 173 files, 3,254,465 bytes; `index.html` is 8,134 bytes (SHA-256 `cf4d38d587ca62785bf7fd11f89cc94bf5c73fff73a80e11edc0b9e99b8328b1`). Output was moved out of the worktree so it cannot be staged with the import. A post-build Git blob and mode check again found exactly the 364 baseline source paths. No files were staged.

## Server and Docker handoff

- `ui/tools/check-api.mjs:18–19,382–394` compares the UI API registry with the management `fn router` in `crates/ck-server/src/management/api.rs` and literal public routes in `crates/ck-server/src/lib.rs`. The baseline has the management router at `api.rs:725`; cooker-next does not yet have it. Retain this check and rerun it on the migrated server. No fixtures, gates, or server inputs were patched to make the check pass.
- The baseline Dockerfile pins `node:24.22.3-bookworm-slim` by digest at line 20, uses `deps` and `dashboard` at lines 54–64 for `npm ci --no-audit --no-fund` and `npm run check`, then copies `COPY --from=dashboard --chown=builder:builder /src/ui/dist ui/dist` in `source` at line 94. `crates/ck-server/build.rs:24–26` requires that directory. For a local backend build, rebuild in its worktree (`cd ui && npm run build`) or copy the verified scratch `dist` there before compiling. Reuse the baseline stage and baseline root Git/Docker ignore entries for `ui/dist` and `node_modules` when migrating packaging, so the image takes its files from the dashboard stage rather than host artifacts. Docker wiring, baseline Node verification, the server release build, and real browser-to-server checks remain unrun here.
