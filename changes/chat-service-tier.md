Fixed

- Chat Completions clients served by a Codex or another Responses upstream get the `service_tier` that served the answer, and its `system_fingerprint` when the upstream sends one. A streamed answer can show the requested tier, such as `auto`, before the last chunks name the one used. Usage records name the tier too.
