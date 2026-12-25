Changed

- The sign-in routes moved to `/admin/v0/sign-ins`, without an alias. `GET /v8/management/oauth/auth-url` and every `/v0/management/*-auth-url` are `POST /admin/v0/sign-ins` with `{"provider", "domain", "webui"}`; `oauth/status` and `get-auth-status` are `GET /admin/v0/sign-ins/{id}`; `oauth/session` and `oauth-session` are `DELETE /admin/v0/sign-ins/{id}`; `oauth/siwc/bind` is `POST /admin/v0/sign-ins/siwc`.
- `oauth/callback` and `oauth-callback` are `/admin/v0/sign-ins/callback`, still without a key, and `POST /admin/v0/sign-ins/{id}/callback` takes a pasted address with the key. A sign-in takes one callback, an address may send 30 callbacks a minute without a key, and every state that no sign-in waits for gets the same `404`.
- `oauth/import?provider=vertex` and `vertex/import` are `POST /admin/v0/credentials/imports`, for Vertex only.
- A sign-in has an `id` of its own. The `state` of the provider's address is no longer answered as a field, named in a path or written to a log. A sign-in is `pending`, `completed` or `failed`, and an unknown one answers `404`.
- The redirect addresses registered with the providers (`/callback`, `/anthropic/callback`, `/codex/callback`, `/antigravity/callback`, `/devin/callback`) are unchanged.
- The version of `/admin/v0` is `0.8`.
