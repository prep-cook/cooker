Fixed

- Antigravity resolves citation redirects in parallel for up to one second per answer. It reuses resolved links and leaves unresolved links unchanged.
- After refreshing a credential, Antigravity retries a project lookup only on a temporary failure. The retry shares the original lookup deadline.
- Simplified Antigravity model probes, credits hints, summary parsing, cooldown rules and user-agent helpers, and removed copies of unchanged history parts.
