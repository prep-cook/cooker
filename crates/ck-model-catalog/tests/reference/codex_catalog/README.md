# Codex catalog Go vectors

`zz_rsfix_codex_catalog_test.go` records Go's Codex client catalog builder at v8.0.35
(`internal/client/codex/models`) with the registry facts it looked up, including a vector
with a native tool_search capability (`upstream.claude.tool-search` on).
`src/codex_catalog_tests.rs` replays `tests/fixtures/codex_catalog_go.json.gz`.

Regenerate (Go 1.26, no network beyond module download) in a scratch worktree of the
reference, never the reference itself:

```sh
cp zz_rsfix_codex_catalog_test.go <scratch CLIProxyAPI>/internal/client/codex/models/
cd <scratch CLIProxyAPI>
RSFIX_OUT=/tmp/rsfix-cat go test -count=1 -run TestRSFixCodexCatalog ./internal/client/codex/models/
python3 -c 'import gzip,sys; sys.stdout.buffer.write(gzip.compress(open("/tmp/rsfix-cat/codex_catalog_go.json","rb").read(), 9, mtime=0))' \
  > <cooker>/crates/ck-model-catalog/tests/fixtures/codex_catalog_go.json.gz
```
