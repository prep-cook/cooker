# Restore the original Rust size gate

Verification owner: workspace requirements and Docker check stage (task 11.3). Fixed baseline `546ca49dec5697ec84f8fb75015c2fafbc4574fc`; media diagnostic `98e4b703b091e09bdcf38dd19b324c618dbbcbe5`; isolated gate input `60124f9c4fb9a2fc7df06210dea00b1b483faf62`. No change to product source, no final gate pass.

## Reconcile inherited bounds

The fixed checker and ratchet yield zero issues on the fixed baseline and 1,075 on `98e4b70`. `/var/tmp/cnx-deferred-image-evidence/audit-original-size.py` uses the fixed scanner and original 657 entries, matches one-to-one actual source by digest, and rejects matches that exceed the original number. Whole-file comparisons ignore only the required leading Source header; the gate still counts that line. Function comparisons require the same qualified name, exact measured line bytes and matching adjacent attributes; ambiguous or rewritten symbols do not get an entry. This measures the same size unit; it does not prove that a moved function's environment or behavior is identical.

- 232 candidate entries retain the original bound: 42 same-key function spans, 34 function spans from exact whole-file moves, and 156 uniquely matched function spans in moved files. There is no inherited whole-file entry in this set.
- Thirteen otherwise exact file bodies exceed their original physical limit after the Source header. The old entries are not transferred; their overages remain visible. Sixty same-key edits and 352 unproven old matches do not receive a proposed bound. The provisional ratchet is conservative, not a declaration that all unmatched entries have been classified as deleted.
- The reconciled inventory is 336 over-cap units (171 files, 165 functions), before any code refactor. This reconciles stale paths and strict inheritance and exposes real remaining work; it does not fix those units.

Manifest and per-entry SHA/line evidence: `/var/tmp/cnx-deferred-image-evidence/size-audit/attribute-checked.sha256` and `attribute-checked/entry-evidence.tsv` beside it.

## Run the actual gate

`60124f9` installs byte-identical baseline `tools/check-rust-size.py` and its tests. The Docker check stage invokes them with `--network=none` as the existing ordinary builder, with `python3` in the image dependency list. The Docker stage was not built. The direct host commands ran as ordinary UID: `python3 -I -B -m unittest discover -s tools -p 'test_check_rust_size.py'` passed 18 tests, including planted violations, and `python3 -I tools/check-rust-size.py` exited 1 on the full diagnostic source with 335 violations. No issue key was added by the test refactor. Extracting the exact deferred Chat usage assertions removed the original 81-line test violation without changing the request/response sequence. `cargo fmt --all --check`, `git diff --check` and four actual netless, locked offline deferred Chat listener tests passed after the move. `restored-diagnostic.sha256` pins the source patch and evidence in the same scratch directory.

Fresh-context Astra review of `98e4b70...60124f9` found no issue with keeping this gate on the diagnostic tree. The review reran all checker states and the four deferred Chat listener cases, and verified the original limits of all 232 carried entries. Review run `96e4a2f5-9cd0-4914-82c0-73e5e608df2c`; served model `openai-api-extension/gpt-6.2-astra`. This is a Medium verdict on the gate change, not High-risk product acceptance.

The remaining 171 files and 164 functions must be reduced or shown to have an applicable original exact bound. This is not completion of 11.3, proof of Docker/BuildKit/aarch64, or review of source above the separate p90 pass bar.
