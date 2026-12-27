# Device-provider fixtures (Kimi, Meta, Devin)

These fixtures originate from the unmodified Go executors and auth code of
CLIProxyAPI at `6fecc6e`, run against a local raw HTTP/1.1 capture server.
The Rust tests (`src/devin_tests.rs`, `src/kimi/tests/auth.rs`, `src/meta_auth_*_tests.rs`;
`exec_devin.rs` and `exec_kimi.rs` in ck-translate) replay the same scripted upstream responses and
compare what the Rust code sends and returns. Expected values are never derived from
the Rust code. The generators record more scenarios than are kept: copy only the files
that exist here.

The expected upstream and captured `User-Agent` in `devin/chat-custom-headers-attrs.json` is
`cooker`, unlike Go's. Reapply this after regenerating; OAuth recordings stay unchanged.

Each executor fixture records:

- `credential`: the auth metadata the Go executor received. Tests point the base URL at
  their own mock.
- `request`: client format, model, stream flag and body.
- `responses`: the scripted upstream answers, in order.
- `upstream`: every request Go sent, with ordered, cased header lines and exact body.
- `downstream`: what the Go executor returned (body, stream chunks or error).
- `extra.usage`: the usage records Go's `UsageReporter` published for the attempt
  (tokens, response model, response service tier, translated reasoning effort), captured
  by a usage plugin. Fixtures recorded before the tier was captured lack `service_tier`.

`vectors.json` holds pure-function input/output pairs from the Go helpers;
`devin/paste_vectors.json` comes from `sdk/auth` (`parseDevinManualPaste`). Devin request
and response bodies are Connect frames, recorded as base64 (`body_b64`).

## Recording provenance

These files come from v8.0.35 (`ae3ee3be`) instead, after Go moved the payload rules
to the end of the pipeline (`868e137`):
`kimi/{chat,responses}-payload-override-after-normalize.json` (a configured temperature
survives the temperature normalization).

Devin's request logs follow v8.0.35 too, where Go logs the payload rules' JSON view of
the protobuf (`FinalizeDevinPayload`) instead of its readable request summary:

- `devin/{chat-payload-rules,chat-payload-nan,interactions-payload-bad-signature,interactions-temperature-infinite}.json`
  are complete v8.0.35 recordings.
- `devin/user-turn-*.json` (refusals of user turns left with media Devin cannot send, Go
  f51624aa) and `devin/user_turns.json` (`CheckDevinUserTurns` after
  `parseInteractionsPayload`) are also complete v8.0.35 recordings.
- In every other Devin fixture, only the `Body:` section of `extra.capture.request` is
  replaced, by v8.0.35's view of the frame that fixture's `upstream` recorded:

  The view comes from the 6fecc6e frame rather than a v8.0.35 recording because v8.0.35
  also changed what Devin sends (its catalog caps `max_tokens` lower), which is not
  ported yet.

`devin/{responses-stream,responses-stream-ordering,responses-stream-trailer-after-content}.json`
carry the `downstream` of a recording at `6fecc6e` with `ed4d972e` and `b0db5448`
cherry-picked in that order (both apply cleanly): the Interactions to Responses
translator's reasoning summary events and per-response fallback item IDs
(`item_<uuid>_<n>`) of v8.0.35, without the Devin request changes that are not ported
yet. The other sections retain the recordings described above.

The fixtures record `buildinfo.Version` as `0.1.0`. The fixture loader puts the running
crate version in its place, so `User-Agent` and `X-Msh-Version` still compare exactly after a
release bump. Values that depend on the machine (Host port, hostname,
OS/arch, random device IDs, timestamps, Devin message IDs, Sentry traces and unseeded
fingerprints) are masked by the tests, which check the Rust
values against their own rules instead. Nothing here contacts a real provider.
