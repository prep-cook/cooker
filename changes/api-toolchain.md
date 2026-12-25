Changed

- The release check moved to `GET /admin/v0/server/latest-version`; `/v8/management/server/latest-version` and `/v0/management/latest-version` answer 404. The answer's field is now `latest_version` (it was `latest-version`). Its errors take the `errors` array, with the codes `update_check_disabled`, `request_failed`, `unexpected_status` and `invalid_response`, and every answer carries `X-Request-Id`.
- `api/openapi.json` describes the `/admin/v0` operations; the dashboard's types are generated from it.
