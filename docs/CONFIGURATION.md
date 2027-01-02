# Configuration

SQLite is the sole durable authority for configuration and OAuth credentials. Select the database with `--db PATH`, then with `CK_DB`. If neither is set, the database is `cooker.db` beside the `--config` path, whose default is `config.yaml`. What client keys with a limit have used is kept in the same database; see [Back up and restore](BACKUP-RESTORE.md). Use the same database path for the server, login commands and config commands. While the server runs, it owns that database. Change the database through the dashboard, the management API or `--management-base-url`, not through an offline command.

YAML is a first-import format, not a watched runtime file. A first start imports the selected `--config` file, or `./config.yaml` when the flag is absent. Later starts do not read it. Only the current layout is accepted: `config-version`, when written, is `8`. Pre-v8 keys such as `port`, `auth-dir` or `claude-api-key` are rejected as unknown settings. Put quotes around text that YAML reads as a number or a boolean, such as `api-key: "12345"`: without them the import is refused. A switch is `true` or `false`, not `yes` or `on`, and YAML tags such as `!!binary` are refused. Import the configuration explicitly before starting the server:

```sh
cooker --db ~/.cooker/cooker.db config validate config.yaml
cooker --db ~/.cooker/cooker.db config import config.yaml
cooker --db ~/.cooker/cooker.db
```

cooker provides no comment-preserving YAML save, file watcher or asynchronous YAML mirror. Change settings through the dashboard or `/admin/v0/config`. A successful atomic commit publishes the new runtime projection. Startup-only settings report `restart_required` instead of claiming to be live. The settings and YAML examples below use the YAML shape: the layout that `config import` reads and the runtime projection publishes. The YAML shape is **not the canonical persisted schema**. The store persists typed resources with stable IDs and revisions. Import preserves OAuth-only provider scope; review unsupported or invalid input instead of assuming that it was dropped silently.

An accepted command hands the new configuration view to its subscribers itself, without rereading the database. A credential change wakes a notification-only reconciliation task. Idle operation does not hash or inspect the published database for changes. Replacing that file while the service runs is not an online command and does not hot-load its rows.

## Terminal UI and LAN discovery

`cooker --tui` opens a terminal UI on a running server and asks for the management key. It connects to `--management-base-url`, else to [`management.base-url`](#management), else to `http://127.0.0.1:` and the configured port.

`cooker --tui --standalone` starts the server in the same process and opens the UI on it without asking for a key. The server stops when you quit. It needs a listener that loopback reaches, without `server.tls`.

`cooker discover` lists the cooker servers and other AI gateways that advertise themselves on the local network. A cooker server advertises only while [`server.discovery.enabled`](#server) is `true`. The options are `--timeout SECONDS` (3 by default, at most 60), `--json`, `--include` and `--exclude` (comma-separated interface names) and `--service-type`. The scan reads no configuration, `.env` file or database.

## Config commands

Without `--management-base-url`, these commands run offline. `config import` takes exclusive ownership, so a running service that uses the same database refuses it. While the service runs, `config validate`, `config export`, `config backup` and `config listener` read its published `--db` file without taking ownership. With no owner, they take ownership and may first republish a surviving working database over `--db`. To back up, follow [Back up and restore](BACKUP-RESTORE.md).

```sh
cooker --db cooker.db config import config.yaml       # FILE=- reads stdin
cooker --db cooker.db config validate config.yaml     # validate a candidate
cooker --db cooker.db config validate                 # validate stored config
cooker --db cooker.db config export --output export.json
cooker --db cooker.db config export --secrets --output private-export.json
cooker --db cooker.db config backup private-backup.db
cooker --db cooker.db config listener                 # committed bind settings
```

To import into a running service, select its management endpoint and key explicitly:

```sh
export CK_MANAGEMENT_KEY=...   # or let the command prompt for it
cooker --management-base-url http://127.0.0.1:8317 config import config.yaml
```

Online commands read the management key from `--password`, then from `CK_MANAGEMENT_KEY`, then from a prompt that does not echo when the command runs in a terminal. Prefer the variable or the prompt: while the command runs, other local users can see a `--password` value in process listings. Without a terminal and without either key source, the command sends no key and the service refuses it.

An address without a scheme means `http` when it names `localhost` or a loopback address and `https` for any other host; an address written with `http://` or `https://` is used as written. The terminal UI and online logins read addresses the same way.

The command submits the configuration through the existing authenticated API and waits for committed runtime publication. It never opens or writes a local `--db`, even when authentication, TLS, transport or persistence fails. The client uses the current global revision as `If-Match`; a concurrent change returns an error (`412`) instead of retrying over it silently. A refused import prints the service's reason and the setting it names, never a value. Use the final endpoint URL: owner mutations under `/admin/v0/` do not follow redirects, including responses without a `Location` header. Existing management access controls and TLS certificate verification still apply.

The TUI's setting and client-key commands acknowledge `/admin/v0/config/apply` only after a direct HTTP200 response with a numeric committed `revision`. A redirected read, an empty success body or HTTP202 is not a saved setting. Generic reads and non-owner requests keep the existing Go-style redirect behavior.

In the online context, only import is supported among config commands. `config export`, `config validate`, `config backup` and `config listener` stay local: while a service owns the database, they read its published file read-only. [Online credential commands](#online-credential-commands) describes online logins, Vertex import and SIWC binding.

`config import` and file-based `config validate` accept YAML of the current layout or the versioned JSON resource envelope. `config export` emits the same management-compatible JSON envelope (`format: "cooker-config"`, `version: 1`, `revision`, `resources`), not YAML, which preserves OAuth-only scope that canonical YAML would lose. Exports redact secrets by default. `--secrets` includes configuration secrets for a lossless full-config export; protect that file as credentials. New output files are private (0600 on Unix). A configuration export is not a credential backup. Use `config backup` for the complete SQLite database, including history and credential secrets.

Installers and health-probe scripts can use `config listener` without parsing YAML or printing secrets. It reads the committed SQLite config and writes exactly three newline-terminated lines: the host the next start listens on, chosen as described for [`server.host`](#server) (an empty line means wildcard), the decimal port (`0` means ephemeral) and whether TLS is enabled (`true` or `false`). It performs no network access and reads no certificate or key file. These are committed startup settings, not proof of the address bound after an unapplied restart-only change. A wildcard probe should use loopback, and an ephemeral port requires the actual runtime address.

## Administration API

The resource API uses the existing management authentication and remote-access policy. Its routes are under `/admin/v0/config` and `/admin/v0/credential-sources`; [Management API](API.md) lists them, and `api/openapi.json` describes every field. `/admin/v0` is EXPERIMENTAL: it changes without backward compatibility.

Resource kinds are `setting` (a top-level section), `provider` (a provider entry), `client-key` and `router`. Reads return `kind`, `id`, `spec`, ordering and description metadata, and revision information. Keep the stable ID when you edit a resource: a provider's list position and its live `auth_index` are not its identity. Redacted secret fields contain `"$secret"`; submit that marker at the same field to preserve the stored secret instead of replacing it with the marker.

Secret-destination checks cover changes to `base-url`, `proxy-url`, headers or provider type while secrets are retained, including secrets omitted from a PATCH or Set. Explicit plaintext resubmission authorizes the intended change. Error `pointer` and `pointers` values are JSON Pointers relative to the affected resource's `spec`, not to the full export envelope.

Every write names what it replaces, as a strong quoted `ETag` in `If-Match`. A write to one resource names that resource's revision, or `If-None-Match: *` on PUT to create it only when it is absent. Apply, import and history restore name the global revision, which the effective config, resource lists, exports and write receipts carry, and `GET /admin/v0/config/revisions?limit=1` lists. A missing condition or a wildcard-only `If-Match: *` returns `428`, because an existence check cannot prevent lost updates; a stale one returns `412` and changes nothing, so reread and reconcile instead of retrying blindly. Weak tags never satisfy the strong comparison and return `412` when no strong tag matches; malformed tags return `400`.

Lists answer `{"<name>": [...], "links": [...]}` and take `limit` and `marker`; the `next` link is relative to the request's URL, and an unknown query parameter returns `400`. Resource and credential-source lists answer everything without `limit`, with the last id or name of a page as its marker. The revision list is newest first, 50 entries without `limit` and at most 500; its marker is a revision number, and it links to the `previous` page as well.

Every configuration write supports `?dry_run=true` and `?message=...` as query parameters only. A dry run validates the entire candidate and shows redacted changes without persisting or publishing them. Validation failures return `422`. When validation identifies a resource field, the error's `resource` names the affected resource and `pointer` locates the field relative to its `spec`; document-wide or parse failures can leave both out. Ordinary validation errors have no `pointers`; secret-resubmission errors list them. `secret_destination_changed` means an edit changed where a retained secret would be sent. Review the destination and resubmit the plaintext secret explicitly at every JSON Pointer in `pointers` (`pointer` names the first) instead of forwarding the redaction marker to authorize a new destination. Error responses expose neither raw secret values nor database or parser internals. After authentication, requests are limited to 16 MiB.

Successful configuration writes return `revision`, `written`, `dry_run`, redacted `changes` and `restart_required`. Non-dry-run writes return the resulting resource ETag, or the global revision ETag for apply, delete, import and restore. Dry-run responses have no ETag because their candidate is not persisted. `X-Ck-Revision` identifies stored state when available, and `X-Ck-Published-Revision` identifies the running projection. History covers configuration only: rolling it back never restores a revoked or deleted OAuth token.

SQLite's resource and global revisions are server-assigned values; a resource spec cannot set them.

API export is redacted unless the request sets `?include_secrets=true`. A single resource read accepts the same parameter and reveals the secrets of that resource only, for a client that needs one secret-bearing setting. JSON imports require the export envelope with `format: "cooker-config"`, `version: 1`, an unsigned integer `revision` and `resources`. Send `application/json` for JSON (a charset parameter is accepted). Send `application/yaml`, `application/x-yaml`, `text/yaml`, `text/x-yaml` or `text/plain` for legacy YAML; unsupported media types return `415`. A redacted export is for review, not a complete disaster-recovery backup. Credential, login and other non-config management operations remain separate.

The masking contract covers `/admin/v0/config` resource and configuration reads, revisions and effective config, credential-list API-key `account` values, and per-key usage. `GET /admin/v0/credential-sources?include_secrets=true` is an explicitly authorized plaintext credential-source interface (without the parameter it answers names and hashes only): bytes are base64 encoded, not encrypted. It is no-store and excluded from capture, like protected credential downloads. Management-key access still permits plaintext credential downloads (`GET /admin/v0/credentials/{id}/download`) and usage queue consumption (`POST /admin/v0/usage/queue/drain` and RESP). HTTP management requests send the key as `Authorization: Bearer <key>`; the RESP usage queue authenticates with `AUTH <management key>`, the only non-Bearer form. Queue records contain provider keys in `source`, and name the client key in `api_key` by the id of its `client-key` resource, not by its value. Protect access to these interfaces.

A RESP command takes at most 16 arguments of 4096 bytes each. A connection has 10 seconds to sign in; a signed-in one may stay idle until `management.secret-key` or `management.allow-remote` changes, which closes it.

### Errors

Every error from `/admin/v0` has one format:

```json
{"errors": [{"request_id": "0192f3a1-7c2e-7d10-9a4b-2f6c1e8d5b37", "code": "not_found", "status": 404,
  "title": "the resource or revision does not exist", "detail": "no such resource", "links": [],
  "resource": "setting/absent"}]}
```

`code` is stable: decide by it, not by `title` or `detail`. `title` is the meaning of the code and `detail` describes this failure. `links` is empty. `resource`, `pointer` and `pointers` appear only where they apply.

`request_id` is the id of the request in the access log. Every `/admin/v0` answer, successful or not, sends it in the `X-Request-Id` header.

A path or method that no route answers returns `404` with `unknown_route`. A request that the HTTP server cannot parse, and a connection lost to a server fault, get no answer in this format.

### Text that is refused

A secret or a card number in a plain text field is refused with `400` before anything is stored or logged. On `/admin/v0` the error's `code` is `sensitive_value` and `pointer` names the field: `/message`, `/description`, `/id`, a path in the resource's `spec`, `/documents/N/name` or `/documents/N/note` in a credential batch, or `/label` of a passkey. The answer never repeats the text; `resource` is only the kind when the id itself is refused.

Checked fields:

- the revision `message`, and a resource's `description` and `id`;
- in a `spec`: `name`, `alias`, `display-name`, `prefix`, the discovery `service-name`, and a provider key's `@id`. Headers, payload rules and metadata overrides are data and are skipped;
- the file name of an uploaded credential document, and the `project_id` and `client_email` that name an imported Vertex document;
- the label of a dashboard passkey;
- a credential's `note`, when it is set through the credential fields or is the top-level `note` of an uploaded or batch document. A note that is already stored passes until it changes.

Fields that hold secrets, URLs and headers are not checked. Neither is the rest of a credential document.

Only these formats count: an `sk-` or `ghp_` key with an unbroken part of at least 16 letters and digits, at least one of them a digit; `Bearer` with a value of at least 16 characters and a digit; a JWT; and a card number of 13 to 19 digits, plain or in printed groups, that starts as an issued number does and passes the Luhn check.

Only new text is refused. A database that already holds such text starts, and can be read, edited, exported and backed up. Restoring one of its revisions or importing its own export also works, because the database or its history already holds the text. The same export imported into another database is refused until the text is removed from it; to move a configuration unchanged, copy the database or use `cooker config backup`. `cooker config import`, `config validate` and the first import of a YAML file apply the same check, and stop with an error that names the field.

### Atomic credential batches

`POST /admin/v0/credential-sources/batch` uses the same management authentication, remote-access policy and 16 MiB request limit. Submit `{"documents":[{"name":"account.json","data":"<base64 of original file bytes>","if_none_match":true}]}`. Names must be distinct managed `.json` basenames, not host paths. The service validates the whole batch with upload validation before it changes credential data, commits the batch once through ordinary owner admission, and preserves the original bytes, including whitespace and opaque fields. The response is `{"status":"ok","saved":N}`. The request does not create a configuration revision and accepts no configuration dry-run options.

Every document names its condition: `if_match` with the 64 hexadecimal SHA-256 digits of its current raw bytes, or `if_none_match: true` to require absence. An item without one is refused with `428` and nothing is written. These are per-document conditions, not configuration revision ETags, and they cannot be combined. A later invalid document returns `400`, and a failed condition returns `412`, with no earlier credential changed. A batch may also contain `deletions: [{"name":"old.json","if_match":"<current raw SHA-256>"}]`; each deletion requires a captured hash. Upsert and delete targets cannot overlap. The service checks all targets and conditions before one mixed owner commit; the response adds `deleted: N` when removals were requested. Deletion-only batches may omit `documents`. A missing or changed deletion source returns `412`, not an unconditional removal. Deleted credentials are revoked before acknowledgement, and a standalone copied database preserves the deletion. Store and publication errors never report success. If a refresh holds a document that the batch would delete, the batch waits, then checks every hash again. The existing multipart credential upload remains separate and can return `207` partial success.

### Online credential commands

While a service owns the database, a terminal sign-in goes through that service. A login flag with `--db` alone is an offline write and is refused with `already owned`. Run the login against the service and type the management key when asked, or export the key as `CK_MANAGEMENT_KEY` first:

```sh
export CK_MANAGEMENT_KEY=...   # the management.secret-key value
cooker --management-base-url http://127.0.0.1:8317 --claude-login --no-browser
```

With the service stopped, the same login flag with `--db` writes the database directly.

Online built-in logins and Vertex import use the credential batch port:

```sh
export CK_MANAGEMENT_KEY=...
cooker --management-base-url https://proxy.example --vertex-import ./service-account.json
cooker --management-base-url https://proxy.example --codex-device-login --no-browser
cooker --management-base-url https://proxy.example --siwc-bind codex-account.json --no-browser
```

`--codex-login` uses the browser flow instead. These commands do not load the local `--db` or `--config`, even when they identify the running owner's database. Before provider work, an authenticated ordinary dry run checks owner admission. Built-in logins read only the `requests` setting with its secrets (the proxy URL can carry credentials), never the complete export. Only `--siwc-bind` also reads the SIWC identifier from `oauth`. They compile through the SQL-free resource importer and compiler. `GET /admin/v0/credential-sources?include_secrets=true` captures original managed bytes, hashes and the owner's managed directory descriptor from memory. The blocking writer hydrates only the files it needs in private client scratch, preserving existing opaque metadata for Codex merges; one conditional batch saves the result. SIWC hydrates its captured target before file validation, device-ID selection or upstream work, Binding replaces the SIWC partition without changing outer Codex tokens or unrelated fields. It refuses a known account mismatch and fills a missing account ID when the sign-in supplies one. Use a managed filename, or an absolute native owner path whose direct parent matches the returned managed directory. Unsupported aliases, nested or foreign paths and missing targets are rejected before authorization, without consulting client filesystem state. The caller's accepted destination is not silently replaced with a client-local file. A replacement or deletion since that captured view returns `412` instead of overwriting or resurrecting it.

The provider's save callback returns success only after the API acknowledgement, not merely after it writes scratch. Redirects, incomplete receipts, TLS, authentication, transport and storage failures do not fall back to a local write. The normal success and failure paths remove private scratch. The inspected Vertex, Codex, SIWC, Kimi/Kimi.ai, xAI, Meta, Devin, Antigravity, Copilot and Claude writers are enabled; command priority decides eligibility, not the mere presence of a supported flag. Their synchronous save runs on an owned, awaited blocking worker. Claude hydrates its captured filename namespace before it enumerates case-folded legacy aliases; the final declared-path callback submits its new canonical bytes and any captured legacy removal in one source-conditioned batch. Login rendering, online and in the dashboard alike, sees only top-level managed files. A Claude login therefore does not merge or remove a legacy alias stored in a subdirectory of the credential directory, as Go does; the alias stays a separate credential. Remove the leftover duplicate after signing in. A declared or captured destination that is missing from the private scratch after a successful render counts as a deletion; any other file-read failure fails the save. Each client's rendering in the shared private scratch holds one operation permit, which rejects overlapping or reentrant saves without blocking. Later saves move the source condition forward only to this client's acknowledged bytes, so a save never acknowledges another renderer's data. A Vertex import fetches no configuration. Codex and Claude logins read the server's `requests` settings for its proxy.

## Database safety and backup

Keep the `--db` snapshot in a private persistent directory writable by the service user (0700 on Unix). Containers require a persistent volume for that directory, not just a mount of an old YAML file. Snapshot publication creates a temporary file alongside the snapshot, syncs that file, atomically replaces the snapshot and syncs the directory before it acknowledges a write. Database files, exports and backups must be private (0600, or equivalent Windows ACLs); they contain provider secrets, client keys and OAuth refresh tokens.

The working checkpoint lives beside the snapshot, at `<snapshot-parent>/.cooker-work/<canonical-db-path-hash>/live.db`. SQLite operations use DELETE journaling and transient connections; the checkpoint is rebuilt from canonical memory. Its directory is private (0700), and database images and transient journals are private (0600). Published snapshots do not depend on WAL or SHM files.

Only one service or offline command may own a selected database. Before workspace inspection or SQLite bootstrap, the owner takes a nonblocking native file lock under `<snapshot-parent>/.cooker-owners/<database-name>.lock`, using the canonical database path. The guard is held through workspace cleanup, so another process cannot split ownership by racing shutdown. Guard files are generated ownership bookkeeping, **not backup or restore inputs**; workspace cleanup never unlinks them. Do not delete them beneath an active owner or contender.

Offline writes, including `config import` and local logins or Vertex imports, refuse a database that another process owns, even when its management API is unreachable. `config export`, `config validate`, `config backup` and `config listener` are read-only only while another process owns the database. They then read its published snapshot file, without taking ownership or touching the working checkpoint. They see the latest completed publication, which can trail an in-flight write. With no owner, they take ownership and can republish a surviving [working database](#database-safety-and-backup) over the snapshot before they read.

Each database's guard is its only cross-process exclusion, so databases in one directory publish independently. A settled owner removes its own working directory. Unresolved recovery checkpoints are retained, and incomplete cleanup is reported. Startup does not sweep another database's abandoned workspace. The working directory is found by the database's canonical path, so keep that path to resume surviving work.

**To back up, copy the `--db` file as in [Back up and restore](BACKUP-RESTORE.md).** A copy made while the service runs is a usable database: an in-progress copy reads one immutable published snapshot; concurrent writes replace its path rather than modify those bytes. The copy can reflect an older completed state, but never a partially written database. `config backup` remains available and encodes the accepted complete state into a new standalone SQLite database. Keep backups private, and stop all server and CLI users before you restore a snapshot. A SQLite backup includes credential state: an old backup can contain revoked tokens, and providers may have invalidated rotated refresh tokens. Configuration-history restore cannot revive those tokens. Logical deletion and SQLite secure-delete settings do not guarantee physical erasure from SSDs, snapshots, backups or the underlying disk.

A normal cold start seeds its working database from the published snapshot. If a valid working database survived an abnormal exit, startup resumes it and synchronously republishes its contents before readiness. Once exclusive ownership is acquired, a missing, empty, uninitialized or corrupt working database falls back to the snapshot; stale PID files do not block that recovery. A supported initialized empty configuration remains valid recovery state. A valid newer unsupported schema is rejected without deleting its checkpoint or replacing the published snapshot, even when its tables are unknown to this build. A transaction committed to the working database but reported failed because publication failed can therefore reappear after resume. The published snapshot is the durable recovery source if the working directory is lost.

### Restore a backup instead of resuming

**Replacing only the snapshot after an unclean exit can be ignored:** a surviving valid live database takes precedence and republishes over the replacement. To force a cold restore:

1. Stop every server and CLI process using the selected `--db` path.
2. After the owner has stopped, make sure the old working database cannot resume. Identify its exact `<snapshot-parent>/.cooker-work/<canonical-db-path-hash>` directory and remove only that stopped owner's directory. PID references alone do not prove that ownership is free. Never delete ownership guards or an active workspace.
3. Copy the backup over the selected `--db` file, preserving the service user's ownership and private permissions (0600 on Unix).
4. Start the server. With no old checkpoint, the server seeds from the restored snapshot. Online imports use its management API; offline commands must wait for the service to stop.

## A complete small import example

```yaml
config-version: 8
server:
  host: "127.0.0.1"
  port: 8317
access:
  api-keys:
    - "your-client-key"
management:
  secret-key: "your-management-key"
oauth:
  auto-quota: false
routing:
  strategy: round-robin
  session-affinity: true
  retry:
    request-retry: 2
observability:
  logs:
    logging-to-file: true
```

## server

| Setting | What it does |
|---|---|
| `host` | The listen address. `"127.0.0.1"` accepts connections from this computer only; `""` listens on every interface. When it is not written, cooker listens on every interface if `access` holds a client key, and on `127.0.0.1` if it holds none. The address is chosen at start: after adding the first key, restart to accept other computers. When the last key is removed while the server runs and `host` is not written, the client routes at once refuse other computers with 401, until a key is added. The Docker image listens on every interface in both cases (`CK_LISTEN_ALL`). |
| `port` | The listen port. The default, also when a configuration does not name it, is `8317`. `0` lets the system choose a free port at each start. |
| `tls.enable`, `tls.cert`, `tls.key` | Serve HTTPS on the same port with the given certificate and key file. |
| `max-request-body-bytes` | An explicit request-body limit in bytes; `0` (the default) or a negative value adds no deployment limit. Changes apply to the next request. Anthropic Messages and token counting accept at most 128 MB (128,000,000 bytes), or this setting when smaller; other client routes retain their 64 MiB ceiling. For the management API this limit is never below 1 MiB, so that a limit set too low can be raised there. Oversized inference bodies return HTTP 413 in the client's protocol. Multipart uploads over the limit are refused even if a complete form occurs before the limit. |
| `trusted-proxies` | Addresses of reverse proxies or tunnels whose `X-Forwarded-For` header is trusted. Set it when a tunnel on the same machine forwards requests, for example `[127.0.0.1, "::1"]`. See [running it safely](GETTING-STARTED.md#running-it-safely). |
| `commercial-mode` | `false` by default. `true` records no request observations and writes no `error-*.log` files. |
| `discovery.enabled` | `false` by default. `true` advertises the server on the local network over mDNS. It does not advertise when cooker listens on loopback only. |
| `discovery.service-name`, `discovery.service-type`, `discovery.subtypes` | The advertised instance name, the service type (`_ai-gateway._tcp` by default) and its subtypes (one per API protocol by default). |
| `discovery.interfaces.include`, `discovery.interfaces.exclude` | The network interfaces to advertise on. |
| `discovery.auth-required`, `discovery.advertise-management` | What the advertisement says about authentication (`true` by default) and about the management API (`false` by default). They change nothing else. |

## access

| Setting | What it does |
|---|---|
| `api-keys` | The client keys that your tools send, as `Authorization: Bearer <key>`, `x-api-key`, `x-goog-api-key` or `?key=`. Keep at least one key here: when the list is empty, any program that can reach the server can use it. Web pages are kept out: while the list is empty, the client API answers 403 to a request that a browser sent for another web site, preflights and WebSocket upgrades included, and to a `Host` that is not an IP address, `localhost` or a name in `management.allowed-hosts`. So add a name there when programs or a reverse proxy reach the server by it, and add a client key for an app that runs in a browser. Health checks are not affected. Adding or removing keys applies to the next request. A list whose keys are all disabled or expired is not empty, and the server then refuses everyone. List each key once; a repeated one is refused. An entry is the key itself, or a mapping, as below. |
| `show-account-quota` | `false` by default. `true` adds the mean remaining quota per provider to [`GET /v1/key/usage`](CLIENTS.md#see-what-a-key-has-left). Only signed-in accounts that can serve at least one model the client key may request count. Every holder of a client key can see the quota of the accounts its models can use. A change applies to the next request. |

### Limits of a client key

An entry of `access.api-keys` that has more than a key is a mapping. In the management API it is the `spec` of a `client-key`.

```yaml
access:
  api-keys:
    - my-own-key
    - key: key-of-a-friend
      expires-at: "2027-01-01T00:00:00Z"
      limit: {tokens: 1000000, reset: month}
      models: ["claude-sonnet-*", "gpt-6-luna"]
      max-concurrent-requests: 2
      requests-per-minute: 30
    - key: key-with-a-budget
      limit: {usd: 12.50, reset: month}
```

| Field | What it does |
|---|---|
| `key` | The key. |
| `disabled` | `true` refuses the key, 401 `API key is disabled`. |
| `expires-at` | From this instant on the key is refused, 401 `API key has expired`. An RFC 3339 time with its offset. |
| `limit.tokens` | How many input and output tokens the key may use in a period. |
| `limit.usd` | How many US dollars the key may use in a period. A number above zero and at most 1000000, with at most six decimal places. |
| `limit.reset` | When the count starts anew: `never`, `day`, `week` (on Monday) or `month` (on the first), at midnight in the server's local time. |
| `models` | The models the key may ask for, at least one. `*` stands for any text, and case does not matter. In YAML, quote a name that begins with `*`. Without the field the key may ask for every model. |
| `max-concurrent-requests` | How many requests the key may have under way at once, from 1. |
| `requests-per-minute` | How many requests the key may begin in any 60 seconds, from 1. |

A changed entry applies to the next request, and to the next turn of an open Responses WebSocket. An open Realtime session, socket or call, ends when its key is removed, disabled or expired, or gets another value. A key that is enabled again, or gets a later expiry or a higher limit, works at once.

To set a limit, give `reset` and exactly one of `tokens` and `usd`. Without a limit the key has no count.

A dollar limit uses the cost recorded at [the effective token prices](#model-prices), added in whole nano-dollars. The estimate uses the same rates for signed-in accounts. It is not what the provider bills. Changing a price does not change earlier charges.

For a dollar limit, both input and output need a price. Zero counts as a price. The server skips accounts and key groups without both rates for the upstream model, including router targets, fallbacks and Realtime sessions. If none qualifies, it returns 403 before sending the request. Set the missing rates under `model-prices` or the group's `prices`. Reading the result of an accepted job does not require a price. The check includes models named by tools. If the upstream chooses or changes a tool model and first names it in the response, the server cannot check that model before sending. Usage without a price adds no cost.

Speech and transcription report no token usage and add no token cost. If no rates are available for a dollar-limited key, set both rates to `0` for the upstream model to allow the request. Transcription duration is not a debit.

Each attempt counts the usage the upstream reports, even on failure, in the period when the attempt ends. A Codex image counts the image tool alongside the main model. A limited request can keep reading for usage for up to 30 seconds after a disconnect. Each finished Realtime response counts at once. Each `response.create` counts as a new request: at the limit it gets an `error` event with code `insufficient_quota` and the session stays open.

At the limit a new request gets 429 `insufficient_quota`. The server neither estimates nor reserves usage in advance, so requests under way finish and can pass the limit. While a count cannot be saved, keys with a limit get 503 `quota_storage_unavailable`.

Counts are saved a few seconds after they change, and a normal stop saves them. A crash loses what was counted since the last save.

The count belongs to the entry, not to the value of the key: a new `key` or a different amount keeps it. Switching between tokens and dollars or changing `limit.reset` starts it anew. Removing the limit or the entry drops the count. An import keeps the count of each key it retains with the same unit and reset period. `GET /admin/v0/usage/client-keys` shows what each key used. The holder of a key sees the same for that key at [`GET /v1/key/usage`](CLIENTS.md#see-what-a-key-has-left).

`models` is compared with the name the client asks for, without a thinking suffix such as `(high)`. For an alias or a model router that is its own name, not the names of the models behind it. An image, video or speech request that names no model asks for the default one of its route. For transcription, the key must allow the required `model` value, including when it is an alias for `grok-stt`. The models named by a request's tools and by the `fallbacks` of a Messages request count as well. Any other model gets 403 `API key may not use model X` and nothing is sent upstream. Model lists leave such models out. A Realtime session is checked when it starts and when it changes its model; reading a job or a stored response is not checked again.

A request takes a place of `max-concurrent-requests` until it is over, however it ends. An open Realtime session is one request; a Responses WebSocket is none, but each of its turns is one. After a client disconnects, a request that is still read for its usage keeps its place until then. One request more gets 429 `API key has too many requests at once`. Past `requests-per-minute` a request gets 429 `API key has too many requests per minute`, with the seconds to wait in `Retry-After`. Starting a Realtime session counts as one request of the minute and each `response.create` in it as one more: past the number it gets an `error` event with the code `rate_limit_exceeded`, and the session stays open. Refused requests do not count, nor do token counts, model lists, and reads of a job or a stored response.

These places are held in memory: a restart forgets them. A lower number ends nothing under way. Requests that began before the key had either number are not counted.

## management

| Setting | What it does |
|---|---|
| `secret-key` | The dashboard and Management API password. A plaintext imported value is stored as its bcrypt hash and is not rewritten into YAML. The `CK_MANAGEMENT_PASSWORD` environment variable also works. When neither is set, every management request answers 403 ("management key not set"). Changing or removing the key signs out every dashboard session permanently: restoring the old value later brings none back. |
| `allow-remote` | `false` (the default) accepts management requests from this computer only, unless `CK_MANAGEMENT_PASSWORD` is nonempty: it also allows remote requests. |
| `allowed-hosts` | The host names management answers to and the other web sites that may call it, as a list of `name` or `name:port`; empty by default. IP addresses and `localhost` always work. Add the name when you open the dashboard or call the Management API through a domain, a machine name or a reverse proxy, and add a panel's host when it runs on another site and sends the key. For example, `[router.example, "panel.example:8443"]`. An entry without a port covers every port. Browsers leave out ports 80 and 443, so `name:443` also matches `https://name`, `name:80` matches `http://name`, and either matches a request for `name`. International names use their `xn--` form. There are no wildcards. While `access.api-keys` is empty, the client API accepts the same host names, but the list opens it to no other web site. Behind a proxy in `server.trusted-proxies`, the names in both `Host` and `X-Forwarded-Host` need an entry. Any other request gets 403 before its key is read and does not count towards the ban. Changes apply to the next request. |
| `passkey-origin` | The address at which passkeys sign in to the dashboard, as the browser shows it: `https://` with a host name, and the port unless it is 443, such as `https://router.example`. Empty, the default, turns passkeys off. `http://localhost`, with or without a port, also works, for this computer only. An IP address is refused, because browsers accept no passkey for one. A name other than `localhost` also needs an entry in `allowed-hosts`. A passkey works only at the host name it was made for: another name here needs new passkeys. See [signing in with a passkey](GETTING-STARTED.md#sign-in-with-a-passkey). |
| `disable-control-panel` | `true` stops serving the dashboard at `/management.html`, where `/` otherwise sends a browser; the Management API keeps working. |
| `base-url` | The server address the terminal UI connects to when `--management-base-url` is not given. When unset, it is `http://127.0.0.1:` and the configured port. |

## oauth

| Setting | What it does |
|---|---|
| `auto-quota` | `true` by default. `false` stops new [background quota reads](PROVIDERS.md#quota-of-signed-in-accounts) without a restart. Manual fetches still work, and the credential list keeps the last successful result. |
| `providers.codex.signin-with-chatgpt-identifier` | The agent name sent when binding Sign in with ChatGPT tokens to a Codex credential (`POST /admin/v0/sign-ins/siwc`); the value is `CLIProxyAPI` when empty. It is also the User-Agent prefix of the requests sent with a SIWC credential. |
| `providers.aistudio.relay-keys` | The keys that may register an AI Studio browser relay at `/v1/ws`, sent like a client key (`Authorization: Bearer <key>`, `x-api-key`, `x-goog-api-key`, `?key=` or `?auth_token=`). Client keys from `access.api-keys` do not register a relay. When this list is empty or unset, or `access.api-keys` is empty, every registration is refused with 403. A registered browser serves requests for every client. Changing the list, or removing the last client key, ends every connected relay session; browsers then register again with a listed key. Ordinary admin reads and exports mask the keys. |
| `providers.codex.chatgpt-keep-alive` | `false` by default. `true` keeps up to 2 idle connections to `chatgpt.com` per proxy for 90 seconds, so Codex HTTP requests skip the TCP and TLS handshake. When off, every Codex request opens its own connection. A published change applies from the next request, without a restart. |
| `providers.codex.header-defaults.user-agent`, `.beta-features` | For Codex sign-ins: the User-Agent cooker sends, and the beta features it sends when the client names none. |
| `providers.codex.live-media-relay.enabled` | `false` by default. `true` makes cooker relay the media of Codex live calls itself. The settings below are checked only when it is `true`. |
| `providers.codex.live-media-relay.max-sessions` | Calls relayed at once, 32 when unset or `0`. One client key may hold a quarter of them, and at least one; its next call gets 429. |
| `providers.codex.live-media-relay.public-ip` | The IP address the relay announces. |
| `providers.codex.live-media-relay.udp-port-min`, `.udp-port-max` | The UDP port range. Set both or neither; the range needs two ports per session. |
| `providers.codex.live-media-relay.disable-private-remote-ips` | `true` ignores the private addresses in the client's offer. It does not block every private peer: an address learned from the peer's own packets during the call is not filtered. |
| `providers.codex.live-media-relay.ice-servers[]` | STUN and TURN servers: `urls`, `username` and `credential`. |
| `providers.antigravity.antigravity-credits` | `false` by default. `true` retries a Claude model request that failed on quota with the account's Google One AI credits. |
| `providers.antigravity.connection-pool.enabled` | `false` by default. `true` keeps idle upstream connections. |
| `providers.antigravity.connection-pool.idle-conn-timeout`, `.max-idle-conns-per-host` | How long (30s by default, at most 210s) and how many (2 by default, at most 100) idle connections are kept. |
| `providers.antigravity.signature-cache-enabled`, `.signature-bypass-strict` | Thinking signature handling: the cache is on by default, and the strict check of bypassed signatures is off by default. |
| `providers.antigravity.sensitive-words`, `providers.devin.sensitive-words` | Words to obfuscate in requests to that provider. |
| `auth-auto-refresh-workers` | How many accounts' tokens are refreshed in the background at once, 16 when unset or not positive. |
| `model-alias`, `excluded-models`, `request-scoped-errors` | [Models of account sign-ins](PROVIDERS.md#models-of-account-sign-ins). |

The private `<canonical-db-path>.credentials` directory is a materialized credential cache and refresh-lock domain. It is not a supported edit or import source, and it is not an independent durable authority. Do not edit or share it: credential state loads from SQLite, and cache edits are not imported. Before a provider writer merges existing settings, the affected files are restored from SQLite under the storage transaction; writes, token refreshes and startup can replace cache bytes. The server does not watch files or poll the database. Configuration and credential changes take effect when the owning service commits them, from the dashboard, the management API or a `--management-base-url` command; an offline command cannot write a database that a running service owns. The service loads the database once at startup and opens SQLite again only to save a commit. Keep the directory private, alongside SQLite. Credential tables are excluded from config export, history and restore; only a full database backup includes them.

Deleting a credential waits for a token refresh that is under way, then checks the hash again. A refresh that changed the credential makes the deletion return `412`: read the credential and delete it with its new hash. If retries are exhausted or shutdown ends the wait, the server returns `409 credential_busy`. See [the management API](API.md).

## upstream

Provider settings that account sign-ins and provider API keys share. Settings left under `oauth.providers`, such as `oauth.providers.codex.header-defaults`, apply to sign-ins only.

| Setting | What it does |
|---|---|
| `codex.disable-codex-cloaking`, `codex.stream-bootstrap-buffering`, `codex.stream-bootstrap-timeout`, `codex.orphan-delegation-compatibility`, `codex.model-level-cooling` | Codex request shaping, stream start-up and cooldown scope. The orphan delegation rewrite behind `orphan-delegation-compatibility` is not available yet on every route. |
| `claude.model-level-cooling`, `claude.disable-cloaking-model-list`, `claude.disable-claude-cloak-mode`, `claude.header-defaults.*` | Claude cooldown scope, cloaking and the fallback request headers (`user-agent`, `package-version`, `runtime-version`, `os`, `arch`, `timeout`, `stabilize-device-profile`). |
| `claude.header-defaults.timezone` | IANA time zone for the `currentDate` reminder, for example `Asia/Tokyo`. The credential's `timezone` takes precedence. Without either setting, cooker uses the host's local time. cooker rejects unknown names. A session keeps the date of its first request. |
| `claude.tool-search` | `false` by default. `true` turns Codex client `tool_search` on Responses requests to Claude into Anthropic native tool search (`defer_loading` tools and `tool_reference` results) on credentials that support it: Anthropic's own API, or a Claude API key with `native-tool-search: true`. Other credentials and models that predate tool search receive the request without `tool_search`. The Codex model catalog then advertises the search tool for a Claude model only when every credential serving it supports native tool search. |
| `xai.inject-x-search` | Adds the `x_search` tool to xAI requests. |

cooker rejects the flat `codex`, `claude`, `claude-code`, `disable-claude-cloak-mode`, `claude-header-defaults` and `xai` keys, and `oauth.providers.claude` and `oauth.providers.xai`, as unknown settings. OAuth-only settings keep their scope instead of being broadened to API-key credentials.

xAI generation uses the Responses API, including for Chat clients. `safety_identifier`, explicit `parallel_tool_calls: false` and `search_parameters` reach xAI. Search parameters are isolated from other providers on the canonical execution path. Requests keep up to 1,000 tools after shaping and optional X Search injection; a larger list fails before sending instead of being truncated. Both execution paths refuse multiple choices, requested log probabilities and unsupported search options before sending. Seed, stop sequences, presence/frequency penalties and logit bias, which xAI ignores, are left out. JSON mode from Chat, Responses and Gemini clients reaches xAI as `text.format: {"type":"json_object"}`. Gemini controls are checked in both snake_case and camelCase. Native reasoning-text events and X Search traces retain their types and indices for Responses clients. Anthropic, Chat and Gemini projections drop hosted search traces; a custom call with a client-declared name stays a client tool unless its call ID starts with `xs_call`. Chat output retains xAI's cost and search-usage extensions. Gemini streaming retains both reasoning-text and reasoning-summary deltas.

Grok token counts use the native xAI tokenizer for sign-ins and API keys, excluding images, files and tokens the chat proxy adds to the request.

With `upstream.codex.stream-bootstrap-buffering: true`, streamed HTTP attempts hold their initial handshake frames within the existing 48-frame / 1 MiB bounds and the optional `stream-bootstrap-timeout` (a duration such as `10s`, a number of seconds, or `off`). A retryable disconnect or upstream rejection before those frames are released can move an unpinned request to the next eligible credential through normal selection. Invalid client requests and request-scoped empty-incomplete failures still stop. Once output is released, the router does not replay it on another credential. Stateful continuations remain pinned: a lost upstream session needs client replay, not an in-place credential switch.

A retired socket's disconnect notification cannot overtake the next attempt's reset and close its healthy replacement. Local validation and prewarm replies also stop when the upstream socket is lost, even when the downstream writer is blocked.

## api-keys

Provider API keys, as opposed to account sign-ins. [Providers and models](PROVIDERS.md#api-keys) describes the entries, their fields and Vertex partner models. It also covers [account model aliases and exclusions](PROVIDERS.md#models-of-account-sign-ins), [error rules](PROVIDERS.md#error-rules) and [payload rules](PROVIDERS.md#payload-rules).

## routing

How the server picks an account for each request. [MULTI-ACCOUNT.md](MULTI-ACCOUNT.md) explains these settings in detail.

| Setting | What it does |
|---|---|
| `strategy` | One of `random` (the default when unset), `round-robin`, `fill-first`, `weighted-round-robin` or `soonest-reset`. cooker refuses a config with any other word. [Routing strategies](MULTI-ACCOUNT.md#routing-strategies) explains each strategy. |
| `session-affinity` | `true`, the default when unset, keeps a conversation on the account that served its first request. |
| `session-affinity-ttl` | How long a conversation stays bound to its account, `"1h"` by default. cooker keeps at most 65,536 bindings of session IDs. A conversation without one is recognised by its messages; cooker keeps up to 220,000 of these bindings, one for each turn, and fewer once they take 64 MB, as when many callers share the server or clients often change their last turn. Beyond a limit the least recently used are dropped before their time. |
| `session-affinity-subagents` | `true`, the default, applies session affinity to subagent requests too. |
| `force-model-prefix` | `false` by default. `true` lists a model of an account or entry with a `prefix` only as `<prefix>/<model>`. |
| `retry.request-retry` | Extra rounds over the accounts after a failed attempt, `0` by default. |
| `retry.max-retry-credentials` | The maximum number of accounts tried per round; `0` means all of them. |
| `retry.max-retry-interval` | The longest wait, in seconds, for an account to leave cooldown before a retry; `0` means no wait. |
| `cooldown.disable-cooling` | `true` keeps failing accounts in rotation instead of resting them. |
| `cooldown.transient-error-cooldown-seconds` | How long to rest an account after a temporary upstream error; `0` means 60 seconds, a negative value turns it off. |
| `cooldown.save-cooldown-status` | `true` preserves cooldowns across restarts in SQLite's separate credential state. One background writer coalesces saves, and graceful shutdown drains pending writes. Cooldowns are read from and written to SQLite only; `.cds` files are never read. Cooldowns are not config revisions: config restore is neither a cooldown reset nor a restoration of token state. |
| `cooldown.max-trusted-cooldown` | A cooker addition. When an account reaches its usage limit, the provider states when the limit resets, sometimes days ahead, and the account rests until then. Providers often reset early, so cooker trusts the stated time for at most this long (`"1h"` by default; a Go duration such as `"90m"`, or a bare number meaning seconds; at least 10 seconds). It then lets the next request through to check the account. If the account is still limited, the next rest is twice as long and never longer than the stated reset. `0` trusts the stated reset, as CLIProxyAPI does. cooker logs an unreadable value and uses the default. |
| `providers.exclude`, `providers.order` | A cooker addition: which providers a request may use and in what order. See [Provider scope and order](#provider-scope-and-order). |

### Provider scope and order

When several providers serve a model, `routing.providers` limits which providers may serve it and in what order (cooker only). Without it, `priority` and `strategy` decide, as in CLIProxyAPI.

```yaml
routing:
  strategy: round-robin              # balances inside a tier
  providers:
    exclude: [provider-x]            # never used for a model named without a prefix
    order:                           # tiers, tried top down
      - [provider-a, provider-b]     # first tier: a and b in turn
      - provider-c                   # second tier: only while the first has no usable account
```

- Selectors are case-insensitive: an `api-keys` entry `name`, a login type (`kimi`, every login file of it), or one login as `kimi/<file without .json>` or `kimi/<email>`. cooker logs unknown or repeated selectors at load.
- Scope: `exclude` applies to models named without a prefix; `provider-x/model` still reaches provider-x.
- Order: cooker tries tiers top down, `strategy` balances inside a tier, and unlisted credentials follow by `priority`. Order only places new conversations. With `session-affinity`, a conversation keeps its usable account even when a higher tier recovers, so its cache stays warm.
- Failover to the next credential follows the entry's `request-scoped-errors` actions; otherwise, the usual handling applies.

`X-Ck-Routed-Provider` names the serving credential's selector. cooker sends it only when `routing.providers` sets `exclude` or `order`, or when a model router served the request.

## load-balancers

A `load-balancers` entry has a `name`, which clients send as the model, and `targets`, each `<provider>/<model>` or `<provider>/*` (the model called `name`). The provider is an `openai-compatibility` entry that lists that model. Targets are tried as tiers from left to right and accounts within a tier are picked at random. The route stays sticky even with `session-affinity: false`. A `name` has no `/` or thinking suffix and cannot equal a `model-routers` name, and a provider appears in one tier only.

## responses

Native continuation is on by default: cooker asks the upstream to store a Responses turn and then can send only what is new with `previous_response_id`, so the upstream may keep the conversation. A turn sent this way leaves no reference of its own, so the turn after it sends the full history again. An upstream that does not echo the id is not tried this way again until cooker restarts. xAI WebSocket turns always send the full history with `store: false`.

Compaction triggers use an upstream summary on Gemini, Meta, Anthropic-compatible Claude API keys and the `api.deepseek.com` OpenAI-compatible relay. All except Gemini also support `/v1/responses/compact`.

| Setting | What it does |
|---|---|
| `responses.native-continuation-exclude` | A list of `*` patterns matched against the provider, the model or `provider/model`; matches do not use native continuation. An `openai-compatibility` entry or `xai` group can also set `native-continuation: false`. |
| `responses.ignore-client-store-false` | `false` by default. `true` also keeps turns a client sends with `store: false`, so it can continue from them. |

The history behind `previous_response_id` is held in process memory and expires with the stream cache. After a restart or expiry the request is refused with `previous_response_not_found`; the client then sends the full input.

## requests

| Setting | What it does |
|---|---|
| `proxy-url` | An outbound proxy for every upstream request, such as `socks5://127.0.0.1:1080` or `http://proxy:3128`. The value is empty, `direct`, `none`, or an `http`, `https`, `socks5` or `socks5h` URL with a host; anything else is refused. A single account can use its own proxy instead; see [per-account proxies](MULTI-ACCOUNT.md#per-account-proxies-and-request-shaping). |
| `passthrough-headers` | `false` by default. `true` passes upstream response headers to the client. Left out are the headers cooker sets itself, `Set-Cookie`, `Content-Encoding`, hop-by-hop headers and those that `Connection` names, and the headers of other AI gateways (`X-LiteLLM-*`, `Helicone-*`, `X-Portkey-*`, `CF-AIG-*`, `X-Kong-*`, `X-BT-*`). |
| `payload` | [Rules that change fields of a request](PROVIDERS.md#payload-rules). Do not let a rule change `model` where a key with a dollar limit may send the request. The server checks the price before applying the rule and can charge for the original model even when it sends a different, unpriced model. |
| `tls-handshake-timeout-seconds` | The seconds a new connection to `api.anthropic.com` (Claude) or `chatgpt.com` (Codex) may take to become ready. A server that accepts the connection but never answers the TLS handshake then fails the attempt, and request retry can engage. The default `0` waits indefinitely. The setting never limits a request once connected. In cooker it also covers the DNS lookup, the TCP connect and a proxy's CONNECT, which Go leaves unbounded. |
| `upstream-timeouts.header-seconds` | Seconds one upstream attempt may wait for the response headers, counted from the attempt's start; default 600. A non-streaming answer arrives with its headers, so this also bounds a whole non-streaming generation; Anthropic directs requests expected to run past 10 minutes to streaming. |
| `upstream-timeouts.idle-seconds` | Seconds an upstream response body may go without sending a chunk; default 300, Codex CLI's own stream idle timeout. A reasoning model that streams nothing while it thinks must answer within it. |
| `upstream-timeouts.total-seconds` | Seconds one upstream attempt may take from its start to the end of its body; default 3600. It ends an upstream that keeps sending without finishing. |

The three deadlines apply to every upstream attempt on the Chat, Anthropic, Gemini, Responses and media routes, including token counts and `responses/compact`. A deadline that expires before the client has received any output fails the attempt as a connection fault: the request moves to the next account and the expired account does not cool down. After output has started, the client gets the protocol's error event, the attempt's usage is recorded once and the request is not retried. A Responses WebSocket turn that Codex or xAI serves over its own upstream WebSocket, and Realtime, Live and WebRTC sessions, keep their own liveness rules under `realtime`. Each value must be a whole number greater than 0; a change applies to attempts that start after it.

Claude accounts ignore `HTTPS_PROXY` and `HTTP_PROXY`; without an explicit proxy, they connect directly. Set `requests.proxy-url` or the account's `proxy_url` when you need a proxy. Claude API keys pointed at a custom, non-Anthropic base URL use the standard transport, which can inherit environment proxies.

## observability

| Setting | What it does |
|---|---|
| `logs.logging-to-file` | `true` writes the log to `main.log` in a `logs` directory, rotated, instead of standard output. |
| `logs.debug` | `false` by default. `true` sets the log level to debug. |
| `logs.logs-max-total-size-mb` | The maximum disk space that the log files may use. |
| `logs.request-log` | `true` records content-free request observations: routes, statuses and outcomes, never header values or bodies. It covers only some routes, needs the [observation directory](INSTALL.md#request-observations) and records nothing while `server.commercial-mode` is `true`. Stored records are bounded by `logs-max-total-size-mb` (32 MB when unset). The full per-request body log is not available yet. |
| `logs.error-logs-max-files` | Each failed inference request, whatever `logs.request-log` is set to, writes one `error-*.log` file to the log directory: time, request ID, method, route, status, elapsed time and, for each attempt, the provider, account, model, upstream status and error class. It never contains request or response text. This many of the newest files are kept, 10 by default or for a negative value; `0` writes none. `server.commercial-mode: true` also writes none. |
| `usage.usage-statistics-enabled` | `false` by default. `true` queues a usage record for each request, for the [usage routes](API.md#usage). Nothing is queued while management is disabled, that is, without a management key. |
| `usage.redis-usage-queue-retention-seconds` | How long a queued record is kept: 60 when unset, at most 3600. |
| `usage.claude-cache-telemetry` | `false` by default. `true`, with `usage.usage-statistics-enabled: true` and management enabled, adds content-free Claude cache observations (`claude_cache`) to the usage queue records. Large request bodies add parsing and hashing work before the upstream send. A collector that does not know the field may drop it silently: after enabling it, check in the collector's own output that `claude_cache` arrives, with the existing traffic and without synthetic requests to a live login. |
| `pprof.enable` | `false` by default. It works only in a build with the `pprof` feature (see below); any other build logs a warning and opens nothing. `true` starts a separate plain-HTTP debug listener, without API keys, management authentication or TLS. It accepts only loopback clients that address the listener's own numeric address, and refuses cross-origin browser requests. Keep the address on loopback; profiling consumes CPU. Changes apply without a restart. |
| `pprof.addr` | The debug listener address, `"127.0.0.1:8316"` by default; an empty or whitespace-only value also uses it. Changes move the listener without a restart. A bind failure is logged without stopping the main server; another config publication retries it. |

The listener needs a Unix build with `cargo build --release -p cooker --features pprof`. Default builds and Docker images exclude it, together with the profiler and symbol resolver.

`/debug/pprof/` lists the two routes. `symbol` accepts program counters in the raw query or in a POST body, separated by `+`; an unstripped build returns more symbol names. CPU `profile?seconds=30` returns a pprof protobuf. Do not use another SIGPROF profiler in the same process.

A listener change cancels the old listener's requests. The listener serves at most 16 connections, reads at most a 16 KiB head and waits 5 seconds for it; a CPU profile lasts at most 60 seconds, one at a time. When the host runs out of file descriptors or memory, the listener stays off until restart. Temporary accept errors keep the listener open and back off from 5 ms to one second; config changes and shutdown interrupt the wait. Addresses require numeric ports; unlike Go, `:` and service-name ports such as `:http` are not accepted.

## models

| Setting | What it does |
|---|---|
| `catalog`, `codex-catalog`, `devin-catalog` | Where the model catalog (`models.json`), the Codex client catalog and the Devin catalog come from: an absolute local path or an `http`/`https` URL. An empty value keeps the default, a download from the CLIProxyAPI project's mirrors that is refreshed every three hours; `--local-model` uses the embedded catalog instead. Any other value, such as a relative path, `~/models.json` or a `file://` URL, refuses the config. |
| `prices` | An absolute path or an HTTP(S) URL serving the models.dev JSON format. Empty uses `https://models.dev/api.json`; `off` uses only the built-in list. `--local-model` replaces an empty source with the built-in list but honors an explicit source. |

The server checks the price source at startup and every three hours. For URLs it uses `requests.proxy-url`, or the environment proxy when that setting is empty. It sends `If-None-Match` when the last accepted response had an `ETag`. A failed read, a body larger than 8 MiB, malformed JSON or a list without a usable input or output rate leaves the last good list in use. The refreshed list takes precedence over the bundled list. If neither list has a price, the server uses published maker rates where available. The refreshed list changes prices, not which models the server serves.

Within each list, a direct match for the source's provider or a provider-qualified name takes precedence, followed by a unique canonical name. Next, the maker's listing under the exact model ID sets the price even if resellers use that ID for other models. If two makers list their own models under the same ID, this step yields no price. Without a maker listing, the listings must agree on the canonical model.

When a model lists supported reasoning levels, an unsupported standard level snaps to the nearest supported level in this order: `minimal`, `low`, `medium`, `high`, `xhigh`, `max`. Ties choose the lower level. Requests below or above the supported range use its lowest or highest level. This applies within a provider family and across families; `none`, `auto`, budgets and models without a level list keep their existing handling. Unknown level strings are not snapped.

## model-prices

Set `model-prices` to override token rates in US dollars per million tokens. Rules match the upstream model name without its thinking suffix. Matching ignores case. `*` matches any run of text, including `/`, and consecutive `*` act as one. The server rejects duplicate `match` patterns within a list, ignoring case. All matching rules apply in file order. A later rule replaces only the rates it names. An omitted rate keeps the lower layer's rate, including any long-input tier; `0` makes that rate free at every input size.

```yaml
model-prices:
  - match: 'vendor/*'
    input: 1.25
    output: 5
    cache-read: 0.2
    cache-write: 0
api-keys:
  openai-compatibility:
    - name: my-provider
      base-url: https://example.invalid/v1
      keys: [{api-key: example-key}]
      models: [{name: vendor/example}]
      prices:
        multiplier: 1.2
        models:
          - {match: 'vendor/example', output: 6}
```

Every upstream API key group can set `prices`. Its `models` list follows the same rules as `model-prices` and takes precedence. The group's `multiplier` applies to all other rates, whether they came from `model-prices` or the list. The multiplier defaults to `1`. Subscription accounts have no group multiplier or group rules. The separate `price` setting on model routers does not affect these costs.

The published maker rates for `gpt-image-2.5-flare`, `gpt-image-2.5-sunburst`, `gpt-image-2.6-flare`, and `gpt-image-2.6-sunburst` are $5 for input, $1.25 for cached input, and $30 for output per million tokens. The input rates use the text token prices.

If neither input nor output has a rate, the tokens are unpriced. Otherwise, an absent input or output rate counts as zero, and an absent cache rate uses the effective input rate. Rates must be between `0` and `1000000`, and multipliers between `0` and `1000`. Values must be finite YAML numbers. The server multiplies and rounds each effective rate to nine decimal places, with ties rounded up. It adds the token charges for each usage report before rounding that sum to the nearest nano-dollar, with ties rounded up.

The server prices an attempt when it ends. It uses the API key group prices the selected credential carried, even if you edit or disable the group during the attempt. It uses the list and `model-prices` in force at settlement. Changes do not alter stored costs or client key counts.

## model-catalog

`model-catalog` sets per-model values by glob over the upstream model name, without a thinking suffix. Only one value exists today: `default-max-tokens`, the `max_tokens` cooker sends to Anthropic Messages for a request that carries no limit (a Chat, Responses or Gemini client may omit it; an Anthropic client must send its own).

```yaml
model-catalog:
  - match: "claude-*"
    overrides: {default-max-tokens: 8192}
  - match: "claude-haiku-*"
    overrides: {default-max-tokens: 4096}
  - match: "claude-opus-*"
    overrides: {default-max-tokens: null}
```

| Field | What it does |
|---|---|
| `match` | A glob over the model name, case-sensitive. `*` matches within one `/`-separated segment, `**` also matches `/`; every other character is literal. |
| `overrides.default-max-tokens` | A positive integer, or `null` to remove a value an earlier entry set. An entry without the key leaves the value alone. |

Every matching entry applies in file order, and a later one replaces an earlier one (an RFC 7396 merge patch). The value for a model is the first of:

1. the `model-catalog` override;
2. the `max_completion_tokens` of the model a Claude account offers, or of the Claude model in cooker's catalog;
3. none. An [Anthropic-compatible endpoint](PROVIDERS.md#api-keys) receives the request without `max_tokens` and decides whether to accept it. For Anthropic's own endpoint, the router skips the candidate and logs `candidate skipped` with `missing_setting=model-catalog default-max-tokens` at info level. If every candidate refuses, cooker returns 400 with the message `max_tokens is required`. cooker never invents a limit.

A limit the client sends is never changed, and token counts need none. A config change applies from the next request. A zero, negative or non-numeric value, or an empty `match`, refuses the config; a fractional number is truncated, as for every integer setting.

## client

| Setting | What it does |
|---|---|
| `codex.optimize-multi-agent-v2` | `false` by default. `true` adapts the multi-agent messages and tools of official Codex clients, so that other providers' models can serve them. |
| `codex.enable-apply-patch` | `false` by default. `true` offers the `apply_patch` tool in the Codex model catalog for models whose providers all support it. |

## multimedia

| Setting | What it does |
|---|---|
| `disable-image-generation` | `false` (default) adds the image generation tool only on eligible signed-in Codex requests. For API-key sources, `false` forwards the client's tool if present and adds none. `true` removes the tool and disables the image routes. `chat` removes the tool except on the image routes. `passthrough` neither adds nor removes it. |
| `gpt-image-2-base-model` | The `gpt-` model that runs image requests on a Codex sign-in, `gpt-5.6-luna` when unset. |

## metadata

`metadata` says where model lists take the facts that the model catalog lacks, such as context length and modalities. It shapes the OpenAI and Codex lists, and in the Anthropic list the token limits `max_input_tokens` and `max_tokens` and the reasoning levels `thinking.levels`. `/v1beta/models` and the Grok Shell catalog do not read it, and requests never do.

```yaml
metadata:
  chain: ["@self", "models.dev/@creator/api_key"]
  models:
    - match: "nim/**"
      chain: ["models.dev/nvidia/api_key", "@self"]
    - match: "**/gpt-image-*"
      overrides: {output_modalities: [image]}
```

`chain` lists the sources in order; when it is absent cooker uses its own list, and `[]` turns the fallback off. A `models` rule matches the model name that clients see, with the glob of `model-catalog`. Its `chain` replaces the chain, where `@default` stands for the top-level one, and its `overrides` is an RFC 7396 patch of the listed fields: `context_window`, `max_input_tokens`, `max_output_tokens`, `input_modalities`, `output_modalities` and `supported_reasoning_levels`. `max_input_tokens` sets only the `inputTokenLimit` of the Gemini model list; use `context_window` for other models.

## worker-threads

`worker-threads: 4` at the top level sets the number of threads that serve requests. Without it, cooker uses the smaller of the CPU count and two. Each extra thread can keep its own pool of freed memory, so more threads mean a larger resident size. Two threads are enough for about 250 requests at once. In a load test on a 2 GHz server with 1,000 requests at once, eight threads cut the median wait for the first byte from 289 ms to 5 ms. The `TOKIO_WORKER_THREADS` environment variable overrides the setting.

cooker reads the setting from SQLite before the request runtime starts. Changing it requires a restart. YAML edits after import have no effect.

## realtime

Use the Realtime WebSocket (`GET /v1/realtime?model=grok-voice-latest`), not WebRTC, for `grok-voice` models with a Grok sign-in or an xAI API key at `https://api.x.ai/v1`.
xAI bills voice by time and reports zero tokens, so a client key with a dollar limit needs explicit input and output prices.

| Setting | What it does |
|---|---|
| `realtime.ping-interval-seconds` | Seconds between the WebSocket pings the gateway sends to a realtime client; default 30. Must be less than `realtime.read-timeout-seconds`. Deploy-only; restart required. |
| `realtime.read-timeout-seconds` | Seconds a realtime client connection may go without a pong before the gateway closes it; default 60. Only a pong extends it. Deploy-only; restart required. |
| `realtime.write-timeout-seconds` | Seconds one write to a realtime client may block before the gateway closes the session; default 10. Deploy-only; restart required. |
| `realtime.max-sockets-per-key` | Concurrent realtime sockets per client key; default 0, no limit. Deploy-only; restart required. |

## model-routers

A model router is a model name, such as `smart`, that picks the model and effort for each request, so the client does not choose. It is modelled on OpenRouter's Jev Router: a judge grades how hard each request is, and the router picks the cheapest model whose measured capability meets that difficulty. Scores and prices come from [Artificial Analysis](https://artificialanalysis.ai/), which requires a free API key:

```yaml
artificial-analysis:
  api-key: aa-...            # without one, nothing is fetched
  url: https://...           # optional: another address for the benchmark data
  cache-file: /var/lib/cooker/artificial-analysis.json   # optional: survives restarts; a new .json file or an earlier cache

api-keys:
  openai-compatibility:
    - name: opencode-zen     # Jev's provider, connected like any other
      base-url: https://opencode.ai/zen/v1
      prefix: opencode-zen
      keys:
        - api-key: sk-...
      models:
        - name: jev-1.13

model-routers:
  - name: smart              # the model clients send; `smart(high)` hints the effort
    tier: balanced           # cost, balanced (default) or quality
    judge: opencode-zen/jev-1.13
  - name: smart-cheap
    tier: cost
    judge: gemini-3-8-flash  # or any chat model this proxy serves
    models:                  # optional: only these candidates, otherwise every available model
      - claude-sonnet-5-5
      - gpt-6-astra(high)    # a suffix keeps only that effort
      - {model: my-deepseek, aa: "DeepSeek V4 Pro", price: {input: 0.3, output: 1.2}}
    fallback-models: 1       # optional: another model when this one fails (default 0)
    providers:               # optional: like routing.providers, for this router only
      exclude: [provider-c]
      order: [provider-b, [provider-a, kimi]]
```

How a request to `smart` is routed:

- Candidates: the `models` list, or every available model, minus models without a usable credential in the router's scope, models in a cooldown, and models whose context window is smaller than the request (4 bytes a token, a base64 attachment 1,600 tokens). Each candidate contributes one variant per effort that Artificial Analysis measured and its route offers, matched by display name, then by ID, or by `aa`. A variant's cost is Artificial Analysis' cost per benchmark task, scaled by `price` (USD per million tokens, blended 3:1) over the list price when `price` is set.
- Providers: a router's `providers` add to `routing.providers` for its requests. Both `exclude` lists apply, prefixed models included, and the router's `order` replaces the global one. The judge follows only `routing.providers`.
- Model fallback: with `fallback-models: N`, a request whose model failed before any byte reached the client moves up to N times to the cheapest untried candidate that meets the same requirement, or else the strongest one left, without a new grade. A request fault or a `stop` rule ends the fallback instead. The conversation moves only after the new model serves.
- Grade: the `judge`, a model of this proxy named as clients name it, grades the user message from 0 to 4 within 10 seconds. It reads the first 4,000 bytes of the message, with reminder blocks stripped. A Jev model (upstream name `jev…`) gets a System One `score` question at its provider's `{base-url}/systemone`, trying each ready credential in `routing.providers` order with an equal share of the time left, outside the scheduler and usage. Any other model is a chat judge, asked through the dispatcher for one digit. cooker skips a router without a judge and never asks a judge that names a router. Without a grade, logged as a warning, request signals stand in: 0 for a short prompt without tools, otherwise 1, plus 1 for tools and 1 past about 50,000 tokens. A client effort (the router's suffix, `reasoning_effort`, `reasoning.effort`, `output_config.effort`, Gemini's `thinkingLevel`) adds -1 (`none`, `minimal`, `low`), +1 (`high`) or +2 (`xhigh`, `max`).
- Pick: the grade maps linearly onto the index range of the candidates' cost/capability Pareto front, moved by -15% (`cost`), 0 or +20% (`quality`) of that range. The cheapest variant within 1 index point of that value serves, because smaller gaps are benchmark noise. A client's effort suffix on the router name (for example `smart(high)`) is added to the chosen route unless that route sets an effort of its own. Without any rated candidate, the first available listed model serves, otherwise the newest available model.
- Conversation: a conversation (the session the server derives) keeps its model for an hour after its last request, so its prompt cache stays warm. Tool-result requests always keep their model; a new user message is graded again and moves the conversation only to a stronger model. The conversation also moves when its model becomes unavailable, leaves `models` or is too small. `count_tokens` neither asks the judge nor binds; image, video and speech routes do not route. A Responses client that chains `previous_response_id` should send `prompt_cache_key`, `conversation_id` or a session header, or each turn can land on another model.

cooker fetches the benchmarks at start, daily, and an hour after a failure; a failed fetch keeps the last data. `X-Ck-Routed-Model` names the model that served a request, and `X-Ck-Routed-Provider` names its provider; `GET /v1/models` and `GET /v1beta/models` list the routers. The Codex client and Grok Shell catalogs, and upstream WebSocket reuse for Responses WebSocket turns that name a router (they run over HTTP), are not covered yet. This setting exists only in cooker; Artificial Analysis data requires attribution under its terms.

## Extending

cooker has no plugin interface. To add a provider or route, modify the source and build your own image.

## Environment

- `CK_MANAGEMENT_PASSWORD`: the management key, instead of `management.secret-key`.
- `CK_MANAGEMENT_KEY`: the key that [online commands](#config-commands) send to a running server.
- `CK_NO_UPDATE_CHECK`: `1` switches off the [latest version check](API.md#models-and-server-version).
- `CK_WRITABLE_PATH`: where mDNS discovery keeps its instance ID, instead of the user's configuration directory.
- `CK_DEPLOY`: `cloud` waits for a configuration before it serves. A missing or blank first-import file stores nothing: add the file and restart, and that start imports it. A stored configuration that holds no settings, or that has `server.port: 0`, also waits: stop the process, run `config import` and start it again. An omitted `server.port` is `8317` and does not wait.
- `TOKIO_WORKER_THREADS`: the number of request threads, instead of `worker-threads`.
- `RUST_LOG`: overrides the log level, for example `RUST_LOG=debug`.
- A `.env` file in the working directory is loaded at start; a variable that is already set keeps its value. The file is UTF-8 with `NAME=VALUE` lines, each optionally led by `export`. Blank lines and lines that start with `#` are skipped. A name is ASCII letters, digits and `_`, and does not start with a digit. A bare value is trimmed, and a `#` after a space or tab starts a comment. A value in single quotes is literal. A value in double quotes has the escapes `\n`, `\r`, `\t`, `\"` and `\\`. A quoted value may span lines. `$` is an ordinary character: nothing is expanded. If a line is invalid, nothing is set and a warning names the line.
- `CK_DB`: the database path when `--db` is not supplied.
- `CK_LISTEN_ALL`: `1` listens on every interface when neither `server.host` nor a client key is configured, instead of on `127.0.0.1`. The Docker image sets it, because a published port does not reach the container's loopback. A written `server.host` takes precedence.
- `XDG_RUNTIME_DIR`: required to serve. cooker keeps its stream pool in `$XDG_RUNTIME_DIR/cooker`; the Docker image sets it.

## Stream memory

The stream pool holds active requests and answers, plus finished streams for opt-in resume, background responses and Responses history.

At startup, cooker sets aside 64 MiB of the lowest finite cgroup `memory.max` for the rest of the process. The frame pool can use up to four fifths of the remainder. With or without a cgroup limit, the pool cannot exceed 4 GiB or half the backing filesystem's capacity. cooker rounds the pool down to whole 16 KiB frames.

The shared metadata limit is what remains of the cgroup memory limit after the pool and the 64 MiB reserve. Without a cgroup limit, cooker sets aside a quarter of the pool size for metadata, or enough for an 8 MiB exchange and a one-eighth reserve, whichever is larger. A request and its dependent responses can use seven eighths of the shared limit, with a minimum of 8 MiB and a maximum of 256 MiB. If the shared limit is below 8 MiB, it takes precedence.

When frames, metadata or stream headers run short, cooker evicts finished exchanges in order of least recent read. It skips protected streams, unsettled attempts and exchanges with attached readers or outstanding reader leases.

If the shared pool cannot admit a new request or Realtime session, cooker returns HTTP 503 `server_busy` with `Retry-After` without sending the request upstream or charging it. A request that exceeds its own storage limit before dispatch gets HTTP 413 without `Retry-After`; shorten or compact the conversation. If a running request cannot allocate its next frame, its stream ends with `stream.storage_exhausted`.
