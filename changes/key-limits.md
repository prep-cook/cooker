Changed

- Every client key can have an expiry (`expires-at`), a token limit (`limit`, starting anew never, daily, weekly or monthly) and an off switch (`disabled`). An entry of `access.api-keys` is then a mapping; a plain key stays a string. A disabled or expired key gets a 401 that says so, a key at its limit gets 429 `insufficient_quota`. The new `GET /admin/v0/usage/client-keys` shows what each key used. See [Limits of a client key](docs/CONFIGURATION.md#limits-of-a-client-key).
- `access.control-keys`, `quota.directory`, `quota.json` and the `cooker quota` commands are removed, and a configuration that names them is refused. The 403 `quota_not_initialized` is gone.
- What client keys used is saved in the database, so `config backup` holds it. The database schema is now 6. An older database does not open.
- Usage records and the request log name a client key by the id of its resource. `api_key` no longer holds the value of a key, and `control_ref` is gone.
- A server whose client keys are all disabled or expired refuses every request; it is not open.
