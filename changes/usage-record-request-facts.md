Fixed

- Usage records carry the client address, the reasoning effort, the requested service tier, the prompt prefix hash, the time to first token and the per-stage timings again.
- `observability.usage.claude-cache-telemetry` adds Claude cache observations to usage records again.
- The gateway again warns when an upstream serves a different model than the one requested.
