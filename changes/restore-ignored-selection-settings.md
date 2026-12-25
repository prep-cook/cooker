Fixed

- A model router no longer refuses a request whose reasoning level the picked model does not list; the level snaps to the nearest supported one, as for a direct request.
- A reasoning suffix sent to a model router applies to that request only; the session's next request is no longer held to the earlier level.
- A model router with no `models` list and no benchmarks picks the newest model again.
- A configured API-key model that declares `thinking.levels` snaps an unlisted suffix level to them when a model router picks it.
- `oauth.request-scoped-errors` applies again at startup and after a config change.
- `oauth.providers.antigravity.signature-cache-enabled` and `signature-bypass-strict` take effect again at startup and after a config change.
- A kept session model that fails falls back within the new message's requirement, and spaces in a pinned level no longer drop the session.
