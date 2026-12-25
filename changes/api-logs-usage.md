Changed

- The log routes moved to `/admin/v0/logs`: `GET` and `DELETE /v8/management/observability/logs` and `/v0/management/logs` are now `GET` and `DELETE /admin/v0/logs`; `.../observability/logs/errors` and `.../request-error-logs` are `/admin/v0/logs/errors`, with `/{name}` for one file; `.../observability/logs/requests/{id}` and `.../request-log-by-id/{id}` are `/admin/v0/logs/requests/{id}`. The old paths answer 404.
- `GET /admin/v0/logs` takes `marker` (it was `cursor`) and answers `lines`, a `next` link in `links` that carries the marker (it was `next-cursor`), `line_count`, `latest_timestamp` and `marker_reset`. An unknown parameter is refused with 400.
- The error logs are listed as `{"files": [...], "links": [...]}`, in pages with `limit` and `marker`.
- `GET /v8/management/observability/usage/api-keys` and `/v0/management/api-key-usage` are now `GET /admin/v0/usage/upstream-keys`, which answers `{"upstream_keys": [...], "links": [...]}`, one entry per provider and key (`provider`, `auth_index`, `success`, `failed`, `recent_requests`), in pages with `limit` and `marker`.
- `GET /v8/management/observability/usage/queue` and `/v0/management/usage-queue` are now `POST /admin/v0/usage/queue/drain`; it still removes what it returns, and answers `{"records": [...]}` (it was a bare array). `count` is unchanged; another parameter is refused with 400 and takes nothing.
- Errors of these routes take the `errors` array, with the codes `logging_disabled`, `log_failed`, `not_found`, `invalid_path` and `invalid_query`, and every answer carries `X-Request-Id`.
