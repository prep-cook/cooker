Fixed

- Usage records name the session, its parent, fork or compaction and where the session came from again, and mark a Claude stream that reported no usage with `usage_observed: false` when `observability.usage.claude-cache-telemetry` is on.
- A request with `"generate": false` is recorded as such, every `x-forwarded-for` line is kept, and Realtime records carry the client-side timings.
