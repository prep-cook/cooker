# Image edits through the shared Flow

Base `bf8dc7b`, M1/task 7.2; baseline `546ca49d` (`inference/images.rs`, `tests/stream_media.rs`, `images_codec`). No adoption or completion of the compound task.

- [x] Captured the JSON edit red: `/var/tmp/cnx-image-edits-red.log` (exit 101, one test failed at expected 200 vs actual 404, no production edits). First green must prove upstream `/v1/images/edits`, original references, mapped model, and one durable debit.
- [x] JSON first green: `/var/tmp/cnx-image-edits-json.log`, 1 passed. The real cooker route sent exactly one JSON `/v1/images/edits` with the resolved upstream model, trimmed prompt, both normalized references and mask, returned the base64 image and persisted balance 100→93.
- [x] Reused image model/feature rules, the same JSON adapter and output egress. Multipart passes through the existing form parser and canonical image codec without fetching URLs. `cnx-image-edits-all-v2.log` records 4 passing image tests. The real multipart case verified the upstream image and mask bytes, mapped model, prompt, and balance 100→93; unsupported content type and missing boundary, prompt or image failed before any send. An earlier build (`cnx-image-edits-all.log`) failed because the test referenced `Part.data` rather than `Part.body`; that compile error is not a runtime result.
- [x] Run the affected shared route and quota integration tests and strict lint. Parent run `/var/tmp/cnx-image-edits-evidence/parent-combined.log`: 119 routes and 7 quota CLI passed, including existing Responses, streaming image generation, scoped replay and both edit paths. `cnx-image-edits-clippy.log` records strict scoped Clippy; format, dependency directions and diff checks passed. Manifests and lockfile unchanged.
- [ ] Close independent image review and remaining ablations. This does not prove deferred jobs, after-commit edit failures or the full baseline media matrix.

The resumed exact Sol run `30556554-7bfa-428c-85fa-bb38ee5acf2f` timed out at 2,400 s after preserving the source, four-test image pass and lint. The parent reran the affected shared tests on the exact patch in `/var/tmp/cnx-image-edits-evidence/frozen.patch`; `frozen.sha256` identifies it. No product adoption.

Tests use `CARGO_TARGET_DIR=/var/tmp/cnx-image-edits-target CARGO_BUILD_JOBS=1 TMPDIR=/dev/shm /var/tmp/netless timeout … taskset -c 0-3 cargo test --locked --offline`. Private fixture quota and real ignored UI assets; no external hosts.
