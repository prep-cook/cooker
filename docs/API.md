# Management API

`/admin/v0` is EXPERIMENTAL: it changes without backward compatibility. `api/openapi.json` describes every operation, parameter and field, and `api/examples.json` holds one answer of each status. Errors have the format of [Configuration](CONFIGURATION.md#administration-api).

## Version

The current version is `0.20`.

`GET /admin` needs no key. It answers `versions`, each with its `id`, `status`, `version` (`0.N`) and `links`, and `passkeys`. It answers 404 while management is disabled.

## Access

Every `/admin/v0` route takes one of two credentials unless its description says otherwise:

- the management key, as `Authorization: Bearer <key>`;
- the cookie of a [dashboard session](#dashboard-session), on a same-origin request that also carries that session's `dashboard_token` in the `X-Ck-Dashboard` header. The cookie is read only when no bearer key is sent.

The management remote-access policy and host-name check apply to both. A request can be refused on any of these routes with:

| Status and code | Cause |
|---|---|
| `401 unauthorized` | The key is missing or wrong, or the session is unknown or expired, or `X-Ck-Dashboard` does not carry its `dashboard_token`. Five wrong keys from one address ban it for 30 minutes; a bad session or a request without a key does not count. IPv6 addresses count together with the others of their /64, here and for passkeys. |
| `403 forbidden` | The address is banned, remote management is off, no management key is set, the host name or web site is not allowed, or a cookie request is cross-origin. Signing out and signing in with a passkey also need `X-Ck-Dashboard`, with any value. |
| `406 api.version_mismatch` | The request sends a `Ck-API-Version` other than the server's. The header is optional. |
| `413 body_too_large` | The body is over the limit. |
| `503 shutting_down` | The server is stopping. |

## Dashboard session

The dashboard exchanges the management key for a session, so that the browser does not keep the key. The terminal UI and CLI keep sending the key.

A session has two secrets, and a request needs both: the cookie, and the `dashboard_token` that the sign-in answers in its body, sent as `X-Ck-Dashboard`. A browser sends the cookie to every service on the same host, whatever the port, so the cookie alone opens nothing. The dashboard keeps the token in `localStorage`, which is separate for each port. No other answer repeats it: a dashboard that lost it has to sign in again. The server holds only hashes of the two, in memory.

| Route | Who may call it | Request | Answer | Refusals to handle |
|---|---|---|---|---|
| `POST /admin/v0/session` | A holder of the management key, as a bearer key; a cookie does not count. | Optional JSON `{"remember": true, "path": "/router/"}`, at most 4096 bytes. `path` is the directory the dashboard is served from, `/` by default; the browser sends the cookie only below its `admin/v0`. | `200` with `dashboard_token`, and `Set-Cookie: cooker_session=...` | `400 invalid_body`, `401`, `403`, `409 key_changed` (sign in again) |
| `GET /admin/v0/session` | The cookie with its `dashboard_token`. A key is ignored. | None. | `204` while the session is live. | `401`, `403` |
| `DELETE /admin/v0/session` | A same-origin request with `X-Ck-Dashboard`, which may have any value; no live session is needed. | None. | `204`, and the cookie is cleared. | `403` |

The cookie is `HttpOnly`, `SameSite=Strict`, and `Secure` over HTTPS. A session lasts 7 days, or 30 with `remember`. It also ends when the server restarts or `management.secret-key` changes or is removed. Signing in again replaces the browser's previous session.

```sh
curl -i -c cookies.txt -H "Authorization: Bearer $CK_MANAGEMENT_KEY" \
  -d '{"remember":true}' http://127.0.0.1:8317/admin/v0/session
```

### Passkeys

A passkey opens the same session in place of the key, at the one address that [`management.passkey-origin`](CONFIGURATION.md#management) names. `GET /admin` answers `"passkeys": true` when the request came to that address; it does not say whether a passkey exists. The terminal UI and CLI do not use passkeys.

The two routes under `/admin/v0/session/passkey` need `X-Ck-Dashboard` with any value, because there is no session yet; on the others a session sends its `dashboard_token` there. Every `POST` comes from a page of that address. `public_key` is the JSON form that `PublicKeyCredential.parseCreationOptionsFromJSON()` and `parseRequestOptionsFromJSON()` read, and `credential` is the browser credential's `toJSON()`.

| Route | Who may call it | Request | Answer | Refusals to handle |
|---|---|---|---|---|
| `POST /admin/v0/session/passkey/options` | Anyone at that address. | Optional JSON, as for `POST /admin/v0/session`. | `200` with `ceremony_id` and `public_key`, and a cookie for the answer. | `403`, `404 passkeys_disabled`, `429` |
| `POST /admin/v0/session/passkey/finish` | The browser that asked for the options. | `{"ceremony_id": "...", "credential": {...}}` | `200` with `dashboard_token`, and `Set-Cookie: cooker_session=...` | `401 passkey_refused` (start again), `403`, `404`, `429`, `503` |
| `GET /admin/v0/passkeys` | A holder of the key or a session. | `limit` and `marker` in the query. | `200` with `passkeys` and `links` | `400`, `401`, `403` |
| `POST /admin/v0/passkeys/register/options` | A live session that sends the management key again, as a bearer key. | `{"label": "Laptop"}` | `200` with `ceremony_id` and `public_key` | `400 sensitive_value`, `401`, `403`, `404`, `409 passkey_limit`, `429` |
| `POST /admin/v0/passkeys/register/finish` | The session that asked for the options. | `{"ceremony_id": "...", "credential": {...}}` | `201` with the passkey, and `Location` | `401`, `403`, `409 passkey_exists` or `passkey_limit`, `503` |
| `DELETE /admin/v0/passkeys/{id}` | A live session that sends the management key again. | `If-Match` with the passkey's `rev`. | `204`; every dashboard session has ended, the caller's too. | `401`, `403`, `404`, `412`, `428`, `503` |

The answer to the options is due within 5 minutes, is at most 32 KiB, and counts once, right or wrong. A refused passkey does not count towards the ban of an address. One address may have 8 answers outstanding and send 30 sign-in requests a minute; all addresses together may have 256 outstanding and send 300. When 256 are outstanding, a new request replaces the oldest one of the address that has the most, whose browser then has to start again. Answers for new passkeys are counted apart from those for sign-ins. A `429` says in `Retry-After` when to try again. After a `503` the change is not confirmed and may still appear with the next write: read the list before repeating it.

## Configuration and credential sources

[Administration API](CONFIGURATION.md#administration-api) describes preconditions, pagination, dry runs and secrets.

| Route | Purpose | A write names |
|---|---|---|
| `GET /admin/v0/config/resources/{kind}` | List resources of a kind. | |
| `GET /admin/v0/config/resources/{kind}/{id}` | Read a resource and its revision ETag; `?include_secrets=true` reveals that resource's secrets only. | |
| `PUT /admin/v0/config/resources/{kind}/{id}` | Create or replace a resource. | Resource revision, or `If-None-Match: *` |
| `PATCH /admin/v0/config/resources/{kind}/{id}` | Apply an RFC 7396 merge patch to its spec. | Resource revision |
| `DELETE /admin/v0/config/resources/{kind}/{id}` | Remove a resource. | Resource revision |
| `POST /admin/v0/config/apply` | Apply several operations atomically as one revision or none. | Global revision |
| `GET /admin/v0/config/effective` | Read the compiled runtime projection, including stable `@id` values and live `auth_index` values. | |
| `GET /admin/v0/config/revisions`, `GET /admin/v0/config/revisions/{rev}` | Read configuration history. | |
| `POST /admin/v0/config/revisions/{rev}/restore` | Restore configuration as a new revision, not credential state. | Global revision |
| `GET /admin/v0/config/export` | Export resources. | |
| `POST /admin/v0/config/import` | Import a resource envelope or YAML. | Global revision |
| `GET /admin/v0/credential-sources` | List the managed original documents and their content hashes; `?include_secrets=true` adds their bytes. | |
| `POST /admin/v0/credential-sources/batch` | Save and delete managed credential documents atomically, without creating a configuration revision. | Each document's SHA-256, or `if_none_match` |
| `POST /admin/v0/sign-ins` | Start a sign-in to a provider; answers its id and the provider's address to open. Use `provider: "kimi-ai"` for kimi.ai and `provider: "kimi"` for kimi.com. | |
| `GET /admin/v0/sign-ins/{id}` | Read whether a sign-in is pending, completed or failed. | |
| `DELETE /admin/v0/sign-ins/{id}` | Cancel a pending sign-in; a later answer stores nothing. | |
| `POST /admin/v0/sign-ins/{id}/callback` | Paste the address the browser ended on. | |
| `POST /admin/v0/sign-ins/siwc` | Bind Sign in with ChatGPT to a stored Codex credential. | |
| `GET /admin/v0/sign-ins/callback`, `POST /admin/v0/sign-ins/callback` | Take a provider's answer without a management key: once, for the pending sign-in of its `state`; 30 a minute from one address, 64 KiB each. | |
| `POST /admin/v0/credentials/imports` | Import a Vertex service account key file as a form's `file`, with an optional `location`. Each account of a project has its own document; importing an account again replaces it. | |

## Credentials

`{id}` is the credential's `id` from the list, percent-encoded. A write to a document names the `document_hash` it was decided on, as `If-Match: "<hash>"`; without a condition the answer is 428, with an old hash 412.

| Route | Purpose | A write names |
|---|---|---|
| `GET /admin/v0/credentials`, `GET /admin/v0/credentials/{id}` | List credentials, or read one, without their secrets. The list takes `name` (id or file name), `auth_index`, `limit` (1 to 1000) and `marker`. | |
| `POST /admin/v0/credentials` | Upload one or more documents: a multipart form of files, or one JSON document as the body with its file name in `?name=account.json`. | `If-None-Match: *` for new ones, the hash to replace one |
| `PATCH /admin/v0/credentials/{id}` | Change fields such as the note, priority or proxy. | Document hash |
| `DELETE /admin/v0/credentials/{id}` | Delete a credential. | Document hash |
| `POST /admin/v0/credentials/batch` | Delete several credentials, or switch several on or off: all of them or none. | Each document's hash, in the body |
| `GET /admin/v0/credentials/{id}/download` | Download the document with its secrets. | |
| `GET /admin/v0/credentials/{id}/models` | List the credential's models, including excluded ones. | |
| `POST /admin/v0/credentials/{id}/test` | Send one billable text request with this credential, even during cooldown. | No document hash. Optional body: `{"model":"name"}` |
| `POST /admin/v0/credentials/{id}/refresh` | Refresh the credential's tokens now. Returns `409 not_renewable` without contacting the provider if the credential cannot be renewed. Sign in again. | Nothing: the refresh takes the stored document |
| `POST /admin/v0/credentials/{id}/cooldown/reset` | End the credential's cooldowns. | Nothing: no document changes |

A credential identifies its provider with `provider`. For a stored document, `updated_at` is the last write time. For credentials that live only in memory, `created_at` records when the server first saw them. `next_retry_after` is the credential cooldown's `retry_at` in UTC.

The credential list, detail and test result include `verification_url`. When Antigravity requires account verification, this is an HTTPS link to `accounts.google.com` for the operator. Otherwise it is `null`. The server keeps the link in memory only. A successful request, a new sign-in or a cooldown reset clears it. The provider's 403 still puts the model in cooldown by default. Waiting does not verify the account.

Credentials and [upstream key usage](#usage) report `recent_requests` as twenty ten-minute windows, oldest first. Each has `start` (UTC, RFC 3339), `success` and `failed`. Identify a window by `start`. To display its range in local time, convert both `start` and the instant ten minutes later.

**List a credential's models.** `GET /admin/v0/credentials/{id}/models` lists only the models this account would serve without exclusions, in registration order. Each entry has two booleans:

- `excluded` is true when the credential's exclusion patterns remove the model. For an OAuth account without its own patterns, the provider's `oauth.excluded-models` apply. An explicit `excluded_models: []` overrides those defaults. Excluded models count toward the page limit but do not become available for routing.
- `testable` is true when the test accepts this model name for a text request. Excluded models and image-only models are never testable. The server checks both the public name and the upstream name behind an alias.

**Test a credential.** Set `model` to an `id` marked `testable: true`. With an empty body or `{}`, the server compares the price of one input and one output token for text chat models. It picks the cheapest, or the first such model if none has both prices. If the named model cannot serve text chat on this account, or no model qualifies, the server returns 400 with `pointer: "/model"` without sending a request.

The test uses the account's normal proxy, headers and token refresh. It sends no request if the account is disabled, needs a new sign-in or already has a test running (409). It never switches accounts or binds a session. Disconnecting cancels the test. There is no answer to resume.

A completed test returns 200 even on refusal or timeout (60 seconds). For example:

```json
{"ok":false,"model":"gemini-3-flash","status":429,"latency_ms":241,"error":{"code":"upstream_error","message":"Quota exceeded"},"verification_url":null}
```

`status` is the upstream HTTP status or `null` without an answer. `error` is `null` on success. Otherwise its `code` is `upstream_error`, `request_failed` or `timeout`. The server bounds the message to 256 characters and masks secrets. The result updates account state like an ordinary request. Reported tokens and cost count against the account, not a client key. Usage records have `api_key: ""`, and costs grouped by `client_key` use the empty value.

**Upload credentials.** The server returns 200 when it stores every file. A 207 lists the stored names in `saved` and each refusal's `name`, `code` and `detail` in `failed`. If no file passes validation, the server returns the first refusal as a standard error, not a list of files.

All credential deletion routes wait for a refresh to release the document, then check every hash again. A stale hash returns 412 without deleting anything. If retries are exhausted or shutdown ends the wait, the server returns 409 `credential_busy`. Reread the hashes before retrying.

**Edit request settings.** Read `GET /admin/v0/credentials/{id}` and send its `ETag` as `If-Match` on `PATCH` to the same path. Both answers include the credential's own settings below. The list omits them. A configuration key shows its settings after group inheritance and overrides. Edit those settings in the configuration: the credential route accepts only `disabled` for a configuration key.

| Field | What the answer shows |
|---|---|
| `prefix` | Model prefix, or `null` when unset. |
| `excluded_models` | The credential's exclusion patterns, or `[]`. This does not include provider defaults. |
| `proxy_url` | Proxy setting, or `null` when unset. A password reads as `$secret`, for example `http://team%40work:$secret@localhost:9011`. |
| `headers` | An object of request header names, or `{}`. Every value is `"$secret"`. |

Credential details, configuration resources and the effective configuration show the proxy address and percent-encoded user name. A user name without a password needs no mask. Proxy URLs cannot have a path beyond `/`. Percent-encode slashes and backslashes in passwords as `%2F` and `%5C`. An invalid URL or one with a query or fragment reads as `"$secret"` in full. Revision history and ordinary exports still hide the entire authenticated URL.

For `proxy_url` on a credential and `proxy-url` under `requests`, on a provider or on one of its keys, send `$secret` as the password to keep the stored password. If you change the scheme, user name, host or port, enter the password again. Without a matching stored password the server returns 400 and points to the field, for example `/keys/0/proxy-url`. The same rule applies to dry runs and JSON imports. Credential document uploads require the actual password, not `$secret` or its percent-encoded form.

Omit unchanged fields or send `"$secret"` back for the same proxy or header. A mask without a stored value is invalid. A refused setting returns 400 with a JSON `pointer` such as `/proxy_url`, `/headers/X-Team`, `/excluded_models/0` or `/prefix`. The document stays unchanged.

The body of a `PATCH` is a JSON object of document fields; a name with dots, such as `meta.inner`, reaches into an object. Values are stored as written, `null` included: this is not the merge patch of configuration resources, so `{"note": null}` leaves `"note": null` in the document. Numbers that an edit does not change keep their text. These fields differ:

| Field | What it takes |
|---|---|
| `disabled` | A boolean, or a string such as `"true"`, switches the credential. Any other value changes nothing. |
| `weight` | An integer; `null` removes it. No dotted names. |
| `request_retry` | An integer; `null` or a negative number removes it. No dotted names. |
| `prefix` | A string without an internal slash or control characters, or `null` to clear it. |
| `proxy_url` | An HTTP, HTTPS, SOCKS5 or SOCKS5h proxy URL, `"direct"` or `"none"` to bypass proxies, or `null` to inherit the default. |
| `headers` | An object of HTTP header names and string values. Entries merge by name. An empty string removes one header. Set `headers` to `null` to clear all. |
| `excluded_models` | An array of strings, or `null`. No dotted names. |
| `use_siwc` | A boolean or `null`. Only `true` enables Sign in with ChatGPT. No dotted names. |
| Fields a Codex sign-in owns | A signed-in Codex credential keeps its stored tokens, `account_id`, `last_refresh`, `email`, `expired`, `plan_type` and `siwc`; sign in again to change them. |

## Credential sources

These routes read and write the original credential documents, for a client that merges a document itself. They take the key or a dashboard session.

`GET /admin/v0/credential-sources` takes `include_secrets`, `limit` (at least 1) and `marker` (the last name of the previous page). It answers `auth_dir`, `credential_sources` and `links`. Each document has `name` and `sha256`; `include_secrets=true` adds `data`, the bytes in base64. It refuses `400 invalid_query` and `500 store_failed`.

`POST /admin/v0/credential-sources/batch` takes no query parameter and at most 16 MiB of JSON: `documents` to write and `deletions`. A document to write has `name`, `data` in base64 and either `if_match` (the current SHA-256) or `if_none_match: true`. A deletion has `name` and `if_match`. The answer is `{"status": "ok", "saved": N}`, with `deleted` when the batch deletes. One refused item stops the whole batch; [Atomic credential batches](CONFIGURATION.md#atomic-credential-batches) has the rules.

| Status | Codes |
|---|---|
| `400` | `invalid_query`, `invalid_body`, `invalid_credential_batch`, `invalid_credential`, `invalid_credential_target`, `sensitive_value`, `invalid_value` |
| `409` | `credential_busy`: retries for a document lock needed for deletion were exhausted or shutdown ended the wait. |
| `412` | `precondition_failed`: a document changed, exists or is gone. Read the list again. |
| `428` | `precondition_required`: an item names no condition. |
| `500` | `store_failed` |

```json
{"documents": [{"name": "account.json", "data": "<base64>", "if_none_match": true}],
 "deletions": [{"name": "old.json", "if_match": "<sha256>"}]}
```

## Logs

These routes read the server's log files and request records. They take the key or a dashboard session. A `next` link in `links` is relative to the request's URL. The application log gives one while there is a log to follow; the error log list gives one while more files remain.

| Route | Purpose and request | Answer | Refusals to handle |
|---|---|---|---|
| `GET /admin/v0/logs` | Read `main.log` and its rotations. `limit` (at least 1), `marker` from the `next` link, `after` (Unix seconds, 0 or more; ignored with `marker`). | `lines` (oldest first), `links`, `line_count`, `latest_timestamp`, `marker_reset` | `400 logging_disabled`, `400 invalid_query`, `500 log_failed` |
| `DELETE /admin/v0/logs` | Empty `main.log` and remove its rotations. | `success`, `message`, `removed` | `400 logging_disabled`, `404 not_found` (no log directory), `500 log_failed` |
| `GET /admin/v0/logs/errors` | List the `error-*.log` files, newest first, whatever `request-log` is set to. `limit`, `marker`. | `files` (`name`, `size`, `modified`), `links` | `400 invalid_query`, `500 log_failed` |
| `GET /admin/v0/logs/errors/{name}` | Download one of those files. | The file, as an attachment. | `400 invalid_path`, `404 not_found`, `500 log_failed` |
| `GET /admin/v0/logs/requests/{id}` | Download the log of the request with this `X-Request-Id`: its stored record, else the newest log file whose name ends in the last eight characters of the id. | An attachment: NDJSON for a record, the text of a file. | `400 invalid_path`, `404 not_found`, `404 records_not_kept`, `500 log_failed` |

`marker_reset` is `true` when the `marker` no longer names a place in the log: `lines` then start over from the newest.

`GET /admin/v0/logs/requests/{id}` answers `404` with `records_not_kept` when no log file has the id and this server keeps no request records: they are only kept when the [observation directory](INSTALL.md#request-observations) exists and is usable. A failure to read stored records answers `500` with `log_failed` unless a log file has the id.

```sh
curl -H "Authorization: Bearer $CK_MANAGEMENT_KEY" 'http://127.0.0.1:8317/admin/v0/logs?limit=100'
```

## Usage

These routes report what client keys and upstream API keys used and their recorded costs, and hand out usage records. They take the key or a dashboard session.

`GET /admin/v0/usage/client-keys` shows where each client key stands, from memory. It takes `limit` and `marker` as below and returns `client_keys` and `links`. It refuses `400 invalid_query`.

Set the [limit](CONFIGURATION.md#limits-of-a-client-key) in the `client-key` resource's `spec`: `limit` requires `reset` and exactly one of `tokens` and `usd`. For example, `{"usd":12.50,"reset":"month"}` sets a monthly dollar limit. Unlike the usage response, `usd` takes a number, not a string.

Each `client_keys` entry has the resource `id` (never the key value), `resets_at` (null for never) and `state` (`ready`, `limit_reached`, `expired` or `disabled`). It also has both of these fields:

- `tokens`: `{"used":7,"limit":1000}` for a token limit, otherwise null.
- `cost_usd`: `{"used":"0.000011001","limit":"12.500000000"}` for a dollar limit, otherwise null. Both amounts are decimal strings with nine places. Costs are estimates, including for signed-in accounts, not provider bills.

The server keeps no count for a key without a limit, so both fields are null.

`GET /admin/v0/usage/costs?from=YYYY-MM-DD&to=YYYY-MM-DD&group=day|client_key|provider|model` adds up the tokens of the requests and their costs at settlement. The amount is an estimate, not an upstream bill.

- `from` and `to` are days in the server's local time, both included, at most 90 days. Without `to` the last day is today, without `from` the first is 29 days before the last. `group` is `day` when absent.
- The answer has `from`, `to`, `group`, `prices_as_of` (the date of the price list in use now), the sums of all rows, and `rows`, each with its `value` and the same sums. The rows are not paged.
- The sums are `requests`, `input_tokens` (cached parts included), `cached_input_tokens`, `cache_write_tokens`, `output_tokens` (reasoning included, and tokens that the upstream counts only in its total), `cost_usd` (a decimal string) and `unpriced_tokens`: the tokens of models without a known price, which `cost_usd` leaves out.
- Every attempt that reports usage counts as one request when it ends, with or without a limit on its key, so a request that was tried again can count more than once. With `group=client_key`, `value` is empty for requests without a client key. The model is the one the client asked for; past 500 models in a day, further ones are counted as `other`.
- An attempt is priced when it ends, by the model sent upstream: an image that a Codex account draws with the image tool costs the tokens of the main model and of the tool's, each at its own price. Uncached input, cache reads, cache writes and output have their own prices, and a long input the dearer ones that some models have. For a dollar-limited Realtime session, the server prices each finished response immediately and records the sum when the session ends. See [which prices apply](CONFIGURATION.md#model-prices). It does not price priority or batch service separately.
- `observability.usage.usage-statistics-enabled` does not affect these counts. They are kept for 90 days and saved within about a minute; a crash loses what was counted since the last save.

It refuses `400 invalid_query`.

`GET /admin/v0/model-prices` shows current base-tier token rates. It takes `limit` (at least 1) and `marker`, returns `links` with the next page when there is one, and refuses `400 invalid_query`.

- `list` shows the active `source` (the path, URL without credentials or query, or `built_in`). `as_of` is the UTC date the refreshed list was accepted or the date of the built-in list. `updated_at` is when the refreshed list was accepted (UTC), or null. `error` is the most recent refresh error, or null. An unchanged response keeps the accepted date and time.
- `models` has one row per upstream model and provider or key group that serves it. `provider` is the provider key, `key_group` is the `provider` resource ID or null, and `model` is the upstream name before aliases and prefixes.
- `price` gives the effective rates as decimal strings in US dollars per million tokens: `input`, `output`, `cache_read` and `cache_write`. A missing cache rate uses the effective input rate. `price` is null when neither input nor output has a known rate.
- `default` has the same four fields and units, but gives the rates from the refreshed list, the bundled list, or the published maker rates, in that order. It excludes overrides, the multiplier, and cache rate fallbacks. Each unnamed rate is null. The whole object is null if neither input nor output has a default rate.
- `multiplier` is the configured multiplier or null. `origin` is the highest layer that supplied a rate: `key_group`, `model`, `list`, `built_in`, or null when unpriced. Published maker rates have origin `built_in`. The multiplier alone does not change the origin.

Change prices through the [configuration routes](#configuration-and-credential-sources). The `models` and `model-prices` settings and the provider resource's `prices` field use the [configuration format](CONFIGURATION.md#model-prices). In `model-prices` and `prices.models`, `match` ignores case and `*` can span `/`. The server rejects duplicate patterns within each list and points to the second entry's `match`.

`GET /admin/v0/usage/upstream-keys` counts the requests of each upstream API key since the server started. It takes `limit` (at least 1) and `marker`. The answer has `upstream_keys`, each with `provider`, `auth_index` (not the key itself), `success`, `failed` and `recent_requests` (the same windows as [credentials](#credentials)), and `links`. `cooldowns` lists why the server does not choose the key now and until when, in the form of a credential's `cooldowns`; it is empty when nothing holds the key back. It refuses `400 invalid_query`.

`POST /admin/v0/usage/upstream-keys/{provider}/{auth_index}/cooldown/reset` ends the cooldowns of the key of that `provider` with that `auth_index`, both as the list writes them, and answers the `models` it covered; an unknown pair is 404.

`POST /admin/v0/usage/queue/drain?count=N` removes up to `N` of the oldest usage records and answers them as `records`; `N` is at least 1, and 1 when absent. A drained record is gone for every reader. Records are queued only while `observability.usage.usage-statistics-enabled` is `true` and management has a key, and expire after `redis-usage-queue-retention-seconds` (60 by default, at most 3600). A client subscribed to the RESP channel `usage` receives new records instead of the queue; a subscriber of `errors` alone leaves them in the queue. The RESP channel `errors` sends an event for each recorded failure of an upstream attempt, with the credential's state after it; an attempt that was cancelled, that a token refresh made good, or whose credential was replaced or deleted meanwhile sends nothing, and a new subscriber gets no earlier events. The subscription of a client that falls 256 events behind ends. Records hold provider keys, and name the client key in `api_key` by the id of its `client-key` resource. It refuses `400 invalid_query`.

```sh
curl -X POST -H "Authorization: Bearer $CK_MANAGEMENT_KEY" \
  'http://127.0.0.1:8317/admin/v0/usage/queue/drain?count=100'
```

## Probes and quota

These routes send a request to a provider from the server, with a credential's token and proxy. They take the key or a dashboard session.

`POST /admin/v0/probes` sends an HTTP request to any host, follows up to ten redirects and answers what the last server sent. A request that carries a credential is not redirected to another scheme, host or port and fails with `502 request_failed`: one with `Authorization`, `Cookie` or a header named as a key, token or secret, with a query parameter named so (`key`, `api_key`, `access_token`, `token`), or with user info in the URL. So does one with `data` when a 307 or 308 asks for it again. The JSON body names `method` and an absolute `url`, and optionally `header` (an object of strings), `data`, `auth_index` and `proxy_url` (`direct` or a proxy URL). `$TOKEN$` in a header value or in `data` is replaced by the token of the credential that `auth_index` names. The answer is `200` with `status_code`, `header` and `body`, whatever that status is. The request has 60 seconds.

| Status and code | Cause |
|---|---|
| `400 invalid_body` | The body, `url` or `proxy_url` is not valid, or `method` or `url` is missing. |
| `400 probe.no_token` | `$TOKEN$` is used and there is no token for it. |
| `502 request_failed` | The request could not be made. |
| `502 invalid_response` | The answer could not be read or is over 64 MiB. |

`POST /admin/v0/credentials/{id}/quota/fetch` runs the credential's usable `quota_probe` first, or the built-in reader for a signed-in Antigravity, xAI, Kimi or Kimi AI account. It takes no body; percent-encode `{id}` as under [Credentials](#credentials).

The result has `observed_at` (UTC, RFC 3339), `subscription` when the provider names a plan, `summary`, `groups` and `server_time_offset_ms`. Buckets carry `id` and the provider's `name` when known. `window` is `five_hour`, `daily`, `weekly`, `monthly` or a provider-specific word. `remaining_fraction` and `reset_time` are absent when unknown. A spending bucket can include `spent`, `limit` and their `currency`. `display_name` identifies the group.

The credential list includes `supports_quota: true` when fetch has something to run. Its `reported_quota` is the last successful result, from a fetch or a background read. Setting `oauth.auto-quota: false` stops new background reads without affecting manual fetches or existing results. The server keeps this field in memory and omits it until the first successful read.

| Status and code | Cause |
|---|---|
| `404 not_found` | No such credential. |
| `501 quota.no_provider` | No usable declared probe or built-in reader. |
| `502 quota.token_refused` | The provider refused the token. |
| `502 quota.verification_required` | Verify the account; the error includes `verify` only for a link to `https://accounts.google.com/`. |
| `502 quota.provider_status` | The provider refused the request for another reason. `detail` names its HTTP status. |
| `502 quota.probe_failed` | The read failed for another reason, or the declared probe failed. |

```json
{"auth_index": "0123456789abcdef", "method": "GET", "url": "https://provider.example/usage",
 "header": {"Authorization": "Bearer $TOKEN$"}}
```

## Models and server version

Both routes take the key or a dashboard session.

`GET /admin/v0/models/definitions?channel=claude` lists the model catalog of a channel, such as `claude`, `codex` or `gemini`; another provider's name lists the models its credentials serve. `limit` (1 to 1000) and `marker` page the list. The answer has `channel`, `models` and `links`. It refuses `400 unknown_channel` (no catalog and no credential has the channel) and `400 invalid_query` (no `channel`, or a bad `limit` or `marker`).

`GET /admin/v0/server/latest-version` answers `{"latest_version": "v1.2.3"}`, the tag of the project's most recently published release, including pre-releases but not drafts. A found tag is reused for 12 hours. It refuses `503 update_check_disabled` when the server runs with `CK_NO_UPDATE_CHECK=1`, and `502` with `request_failed`, `unexpected_status` or `invalid_response` when the check fails.
