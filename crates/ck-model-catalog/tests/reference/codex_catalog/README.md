# Codex model fixtures

`crates/ck-provider/tests/fixtures/codex_client_go.json` records the Codex client tools and model selection from CLIProxyAPI at `6fecc6e`. The `spawn_models` vector uses the static catalog. The `prepare_tools` and `optimize` vectors register two models and store the resulting model list in `markdown`.

`tests/fixtures/codex_catalog_go.json.gz` records the Codex catalog from v8.0.35. It includes the registry facts the builder used and a case with native `tool_search` enabled. `src/codex_catalog_tests.rs` replays these cases.
