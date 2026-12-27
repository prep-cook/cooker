# Decisions

Decisions that govern the code and that neither the code nor another document explains. Each entry gives the rule, the reason and where it lives. Paths are under `crates/`. Exceptions to the development rules are in [REQUIREMENTS.md](../REQUIREMENTS.md#exceptions).

## Usage and charging

- **Every prompt token counts as input.** Uncached, cache-read and cache-write tokens are all input and all charged, also when an upstream reports them apart, as Devin does. Reason: a request that writes to the cache would otherwise be charged too little. Where: `ck-provider/src/devin_wire/response.rs`, `ck-provider/src/usage_snapshot.rs`.
- **Output tokens include reasoning tokens, for every source.** A Chat client's `completion_tokens` includes `completion_tokens_details.reasoning_tokens`. Reason: one meaning for all upstreams keeps charges and client totals comparable. Where: `ck-provider/src/usage_snapshot.rs` and the codecs in `ck-provider/src/codec/`.

## Accounts

- **An Antigravity account suspended for a terms of service violation is disabled until a person enables it or signs in again.** Only a 403 `PERMISSION_DENIED` whose `ErrorInfo` reason is `TOS_VIOLATION` counts; every other 403 only cools the account down. Reason: a person has to lift the suspension, and the token of such an account still refreshes, so a retry or a refresh proves nothing. Where: `ck-provider/src/antigravity.rs`, `ck-server/src/runtime/credential_store/outcomes.rs`.

## Client requests

- **At most 65,536 requests hold a request ID at once; the next one gets 503 `server_busy`.** This is not a setting. Reason: a setting is worth adding only when one process must hold more requests at once. Where: `ck-data-control/src/request_id.rs`.
- **A Gemini generate request through a forced alias takes its buffered or streaming form from the action only when neither `alt` nor `$alt` is present.** An explicit key keeps its own meaning, also when it is empty or `sse`. Reason: the client chose the form. Where: `ck-server/src/flow/client.rs`, `ck-server/src/net/access.rs`.

## Configuration and management

- **A setting that nothing reads is refused as unknown.** Reason: an accepted setting without effect misleads the person who sets it. Where: `ck-config/src/schema.json`.
- **No request deletes all credentials.** A batch names each document and its hash. Reason: a mistaken or outdated request cannot remove an account that its sender did not see. Where: `ck-server/src/management/api/v0/credentials.rs`.
- **Reading the usage queue is a `POST`.** Reason: it removes what it answers, and a `GET` may be repeated or prefetched. Where: `ck-server/src/management/api/v0/usage.rs`.

## Request observations

- **An observation counts what the gateway dispatched to an executor, not what was sent on the wire.** Physical sends are recorded as unknown, and the outbound model as unavailable unless an executor states it. Reason: an executor can retry or stop before it sends, and only proven facts are recorded. Where: `ck-server/src/observability/capture/projection.rs`.
- **A model that the catalog does not know is recorded as a number that has a meaning only within its request.** Neither the name nor a hash of it is kept; past the limit the observation is dropped and the request goes on. Reason: a client can put any text in a model name. Where: `ck-server/src/flow/call.rs`.
- **Token count observations use schema `obs1.v2`, all others `obs1.v1`.** Reason: only the count record changed its form. A binary that knows only `obs1.v1` needs an older snapshot; see [Back up and restore](BACKUP-RESTORE.md#observation-history-when-rolling-back-the-binary). Where: `ck-server/src/observability/capture/object.rs`.
- **A token count rejection that does not count against the account still appears on the RESP channel `errors`.** Reason: the outcome of the attempt already shows the rejection, whether or not observations are on. Where: `ck-server/src/flow/attempts.rs`, `ck-server/src/flow/lease.rs`.

## Debug listener

- **`/debug/pprof/cmdline` answers 404 and is not listed.** Reason: process arguments can hold secrets. Where: `ck-server/src/observability/pprof/routes.rs`.
- **Turning the listener off, or moving it, cancels sampling, and native work that is already running is tracked until it exits.** Reason: a timeout or a dropped handle does not prove that native work stopped. Where: `ck-server/src/observability/pprof.rs`.
- **Every answer of the service carries `Cache-Control: no-store`.** Only the empty 400 or 431 that the HTTP library sends for a malformed or oversized head lacks it. Reason: the service never sees such a request. Where: `ck-server/src/observability/pprof/routes.rs`.

## Open

- Which request content may an explicitly enabled capture keep, so that it helps an operator and never stores a credential or a private continuation reference, not even in a temporary file?
- Should a deferred xAI image with `output.upload_urls` be refused, or polled by the service itself? xAI can deliver it to the client's storage without a poll, and its usage is charged only when a client polls (`ck-provider/src/xai_media/jobs.rs`).
- Should CI build and test the `ck-server/pprof` feature? It does neither now, so the CPU profiler and symbol resolver are unchecked there.
- How are three things to be verified: requests to real upstreams, a load test that compares reported usage with the total charge, and recovery when the process stops during a save?
- Should Chat destinations support Responses local shell calls? Chat has no native shell tool. The fence omits optional hosted tools and refuses forced use or unrepresentable history (`ck-provider/src/codec/chat/request_tools.rs`). Revisit when a client needs a local execution bridge, including action validation, naming conflicts and streamed results.
- Should a Muse destination accept client-supplied reasoning envelopes without stored provenance? The Codex request converter accepts GPT signatures, not Muse signatures (`ck-provider/src/xlate/codex_claude.rs`). Revisit when the destination can establish the producer of the replayed reasoning.
