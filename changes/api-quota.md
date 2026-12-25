Changed

- `POST /v8/management/requests/api-call` and `POST /v0/management/api-call` are now `POST /admin/v0/probes`. The body names the credential by `auth_index`; the spellings `authIndex` and `AuthIndex` are no longer read; errors use the `errors` envelope of `/admin`, with the codes `invalid_body`, `probe.no_token`, `request_failed` and `invalid_response`.
- `POST /v0/management/quota/fetch` is now `POST /admin/v0/credentials/{id}/quota/fetch`, with no body; `{id}` is the credential `id`, percent-encoded. The quota has snake_case fields (`tier_name`, `display_name`, `remaining_fraction`, `reset_time`, `server_time_offset_ms`); errors use the `errors` envelope, with `not_found`, `quota.no_provider` (501) and `quota.probe_failed` (502).
- The management API version is `0.5`.
- The access log shows `***` for the credential id in `/admin/v0/credentials/` and `/admin/v0/credential-sources/` paths, since it can be an account name or mail address.
