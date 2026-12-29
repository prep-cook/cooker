# State and concurrency

For someone who changes the server: who owns each piece of state, where it lives, what guards it and what a crash leaves behind. Paths are under `crates/`.

## Where state lives

- **Database** (`--db`): the only durable authority. It holds the configuration and its revisions, credential documents, cooldowns, client key counts, usage per day and passkeys.
- **Memory**: everything a request reads. Disk is opened only to save.
- **Files**: caches and lock files built from the database, the stream pool, logs and request observations.

## Database and owner gate

`ConfigStore` (`ck-server/src/store/config_store.rs`, `config_store/`) owns the database. The schema, the in-memory `State` and the file operations are in `ck-utils/src/config_db/`.

- One process owns a database. It holds a file lock in `.cooker-owners/` beside the database (`config_db/disk.rs`).
- Readers clone an `Arc<State>` from an `RwLock`. A `State` never changes.
- Writers take one mutex, the **owner gate** (`ConfigStore::writer`). Configuration commits, credential writes, cooldowns, key counts, usage per day and passkeys all pass through it.
- A save writes a new image to the private checkpoint `<db-parent>/.cooker-work/<hash>/live.db`, then to `--db`. Each file is built beside its target, synced and renamed over it (`config_store/published.rs`).
- Then the new `State` replaces the old one in memory and subscribers are told (`config_store/state.rs`, `notifications.rs`). A subscriber cannot submit a command from its callback.
- A save that replaced the checkpoint and then failed is kept as pending. The next writer finishes it first; until it succeeds, ordinary writes fail.

A crash leaves `--db` as the last completed publication. A surviving checkpoint may be newer: the next start resumes it and publishes it before serving.

## Configuration and revisions

Module: `config_store/commit.rs`; installation in `ck-server/src/runtime/config_publication.rs`.

- A commit checks the named revision, validates the whole candidate and writes one revision. A commit that changes nothing writes none: it answers the present revision with `written: false`.
- The commit installs the runtime view before the owner gate is released. `Runtime::config_commit` serializes installs.
- The client key check of an HTTP inference request takes one view, one set of provider rules and one credential set (`Runtime::routing_snapshot`, `net/access.rs`), and the request keeps them to its end. A Responses WebSocket takes a new snapshot for each turn.
- The requests of a client key with `max-concurrent-requests` or `requests-per-minute` hold a place in `ck-data-control/src/places.rs`, in memory and under the key's id. One lock per key covers both checks and the taking. An install changes the numbers and forgets keys without one. The place is free once every holder of the request has left it: an attempt leaves before its client can read the end of the answer. A Realtime session holds one place until it ends; its responses take none and only count towards the minute.
- Startup-only settings are not applied by an install; the write reports `restart_required`.

## Accounts and refresh locks

Modules: `ck-server/src/runtime/credential_store.rs` and `credential_store/` (the live set), `ck-server/src/store/credential_store.rs` (documents), `ck-server/src/store/held_login.rs` (a finished sign-in until the store accepts it).

- Documents are database rows. The directory `<db>.credentials` is a cache that provider file code reads and writes; it is rebuilt at start.
- The live set is an `RwLock` of immutable credentials with a revision per credential and an epoch for the set.
- A write holds, in order: the owner gate, the reload gate (shared for one credential, exclusive for a set replacement), that credential's write lock, then the set.
- A refresh or sign-in result (a grant) is saved under those locks, but published without the reload gate and the credential's write lock: `write_admitted` (`credential_store/writes.rs`) drops both, publishes, then takes them again and looks the credential up anew. Publication can take the reload gate exclusively, so keeping them would deadlock.
- A refresh holds that credential's preparation lock (`tokio::sync::Mutex`), then an exclusive `flock` on `<document>.lock`, spends the grant and commits. So one refresh token is not spent twice.
- A Codex refresh runs in its own tracked task: a cancelled caller does not stop it.
- A token or sign-in result that the provider has already issued but that cannot be saved yet stays in memory, and the old source is not used for requests.

A crash between a provider issuing a rotated refresh token and the save loses the new token. The account then has to sign in again.

## Cooldowns and selection

Modules: `ck-data-control/src/select.rs` (tiers, session affinity, message matching), `ck-quota/src/upstream.rs` (cooldowns, probes, rotation), `ck-server/src/store/cooldowns.rs` (saving).

- `Selector` has one mutex and `Upstream` has another. Take the `Selector` lock first. Neither calls out while locked.
- Affinity and message matching are memory only. A restart forgets them.
- With `routing.cooldown.save-cooldown-status`, one thread saves the latest cooldown snapshot through the owner gate. A newer snapshot replaces a queued one. It rests one second after each save so that other writers get the gate; shutdown ends the rest and saves what is queued.

A crash loses cooldowns not yet saved, and all of them when saving is off.

## Client key counts

Modules: `ck-quota/src/lib.rs`, `ck-server/src/store/config_store/key_usage.rs`.

- `Quota` keeps the counts behind one mutex. Settling a request only changes memory.
- One background writer saves the whole image a few seconds after a change, one save at a time, through the owner gate.
- While a save fails, admission of keys with a limit stops until a retry succeeds.

A crash loses what was counted since the last save. A normal stop saves it.

`GET /v1/key/usage` reads the counts and changes none. Its refused lookups are counted by address in memory, behind a mutex of their own and for at most 4096 addresses (`ck-server/src/net/key_usage.rs`).

## Usage and costs per day

Modules: `ck-server/src/observability/usage_costs.rs`, `ck-server/src/store/config_store/usage_days.rs`.

- `Costs` keeps the counts of the last 90 days in memory behind two mutexes: `counted` for what was counted since a save or a report last moved it, `kept` for the days themselves. `kept` is taken first.
- Settlement reads the current config and price list before locking `counted`. The catalog updater publishes each valid price list under a separate lock. Settlement releases that lock before counting. Reports are added up, and days copied for a save, under `kept`.
- The first count after a save starts one task, which saves the changed days a minute later, one save at a time, through the owner gate. Neither mutex is held while the database is written.
- Older days are dropped when they are loaded and whenever the days are read, and deleted from the database by the next save.
- A failed save is tried again a minute later. It does not affect requests.

A crash loses what was counted since the last save. A normal stop saves it.

## Dashboard sessions and passkeys

Modules: `ck-server/src/management/api/session.rs`, `passkeys.rs`, `passkeys/ceremonies.rs`, `v0/passkeys.rs`; storage in `config_store/passkeys.rs`.

- Sessions and passkey requests in progress are in memory, each behind its own mutex. Of a session's two secrets, the cookie and the `dashboard_token`, only the hashes are kept. A restart signs every dashboard out.
- A changed or removed management key, or a deleted passkey, ends every session. A sign-in that began before gets none.
- A passkey request is removed before its answer is checked, so it is used once. Their number and rate are bounded.
- Passkeys themselves are database rows outside configuration revisions, exports and imports.

## Usage records and logs

- The usage queue is in memory, behind a mutex, with a retention time (`ck-server/src/observability/usage.rs`). A RESP subscriber receives records instead.
- Request counts of upstream API keys are in memory (`credential_store/outcomes.rs`).
- Request observations are files written by one owner (`ck-server/src/observability/capture/`). `observability/logging.rs` writes the application log and `error_log.rs` the `error-*.log` files.
- The `cooker: request` line adds `upstream_code` and `upstream_type` for failed attempts. A missing value is `-`. A value longer than 64 characters or containing characters outside `[A-Za-z0-9_.-]` is `other`. The line never includes the upstream message.

A restart or crash empties the queue and the request counts.

## Streams and response history

Modules: `ck-stream/`, `ck-data-control/src/continuation.rs`, `ck-server/src/flow/finalizer/`.

- Request and response bytes are in one memory-mapped pool under `$XDG_RUNTIME_DIR/cooker`. The pool file has no name once open, where the kernel allows it.
- Published bytes do not change. Readers hold leases, and retention evicts by age and space.
- Eviction takes the retention fence exclusively, then the cache mutex, then the state mutex of one stream at a time (`ck-stream/src/cache/evict.rs`).
- A reader or writer that locks a stream's state and finds eviction running drops the state, waits for the fence, then locks the state again (`Retention::lock_stable`, `cache.rs`). Never wait for the fence or the cache mutex with a stream's state locked: eviction would wait for that state.
- The Responses history index is in memory and points at retained streams. It is scoped by a hash of the client key's value. A background turn over HTTP has its entry before its client gets the ID: a buffered one before it is queued, a streamed one when its attempt commits. The entry holds the token that cancels the turn.
- A Responses WebSocket knows the ID of its running response only while that response is open (`flow/websocket/interrupt.rs`). An interrupt first releases the response's place in the history index, then cancels the turn, so the turn before it stays the one to continue. A response already published there has ended, even if its last event is still on the way: its interrupt is refused. The lock of the index decides between the two.
- The finalizer of an attempt is owned by the service, not by the client connection. It settles usage once and then releases the streams.

A restart or crash loses every stream and the history index.

## Lock order

Take locks in this order and do not take an earlier one while holding a later one:

1. `Management::disk`: management writes of configuration and credential files.
2. Owner gate.
3. `Runtime::config_commit`.
4. Credential reload gate, then one credential's write lock, then the credential set. Drop the gate and the write lock before publishing a grant.
5. `Selector`, then `Upstream`.

`ck-stream` has its own order: retention fence, cache mutex, one stream's state.

A refresh holds its preparation lock and document `flock` while it later takes the owner gate. Code that already holds `disk` or the owner gate therefore only tries a document `flock` and never waits for it.

## Shutdown

Modules: `cooker/src/lib.rs` (order), `ck-server/src/runtime/state.rs`, `net/listener.rs`.

1. On the signal, a 30 second limit starts, management and credential preparation stop taking new work, and background jobs are told to stop.
2. The listener stops accepting and lets exchanges in progress finish. At the limit they are cut and their reported usage is charged.
3. Management work is joined. Work still running shortly after the limit is left behind.
4. The runtime waits for finalizers, observations and refresh tasks, saves the usage per day, waits for the last cooldown save, then closes the stream pool.
5. The quota writer saves the counts last (`cooker/src/main.rs`).

When the store is dropped it removes the checkpoint directory, unless a publication is unresolved, and releases the owner lock.
