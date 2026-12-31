# Changelog

User-visible changes of cooker, newest first. An alpha version may change the API, the settings and the stored data without a migration.

## [Unreleased]

Entries live in [changes/](changes/) until release.

## [0.1.0-alpha.11] - 2027-01-01

### Added

- Codex can compact a long conversation on Gemini API accounts, as it already could on Antigravity accounts. (#177)

### Changed

- Requests of a signed-in Antigravity account name version 2.43.1 or newer; an older version named by the update service is raised to it, so that newer models stay available. (#168)
- Responses, Claude and Gemini conversations nearly three times as long as before fit within the same request metadata limit. (#173)
- Longer conversations fit within the same request metadata limit. (#169)

### Fixed

- Claude requests keep the question when it follows a date reminder in the same text block of the first message. (#176)
- Interactions requests keep Gemini tool calls and results linked even when the client omits some IDs. (#171)
- An account is now marked for an upstream failure even when the client disconnects before the failed attempt has settled. (#172)
- HTTP and WebSocket Responses requests now return 413 instead of asking clients to retry when the conversation cannot fit in storage even with no other requests running. (#174)
- Requests from the Codex extension for VS Code now use the account’s own token instead of the exchanged token that could cause HTTP 401 errors. (#170)

## [0.1.0-alpha.10] - 2027-01-01

### Changed

- A request to Claude reaches the upstream sooner in long conversations: placing the cache markers reads the history once instead of several times. (#164)
- A request to Codex reaches the upstream sooner in long conversations: editing it no longer reads the whole history once for every setting. (#163)
- Requests with many short turns or tool calls reach the upstream with less CPU spent on writing their stored records. (#166)
- Long conversations with many short turns or tool calls reach the upstream sooner: each stored request record now takes less CPU to write. (#160)
- A long conversation reaches the upstream sooner: finding its session no longer decodes the whole request. (#162)

### Fixed

- Chat, Responses and Images answers from an upstream that names no creation time now carry the time the answer started instead of 0. (#161)
- Resetting an account's cooldowns now holds when a request sent before the reset is refused for a usage limit afterwards; the account stays in use. (#158)
- An upstream's 429 that no other account can take over now carries `Retry-After`: the seconds until the first eligible account recovers. (#159)

## [0.1.0-alpha.9] - 2026-12-31

### Added

- The dashboard is gnocchi 0.1.0-alpha.18. "Check quota" works for a signed-in xAI account: it shows the weekly and monthly limit, when each resets, and the plan.

### Changed

- Requests of a signed-in xAI account name version 1.0.122 of the Grok CLI, the current release, instead of 1.0.44. (#155)

## [0.1.0-alpha.8] - 2026-12-31

### Fixed

- The dashboard is gnocchi 0.1.0-alpha.17. In a window too narrow for its side rail, the Overview shows "Needs attention" and "Back soon" in the page instead of a sheet over it that could not be closed. A source that is switched off no longer marks every model "Partly excluded".

## [0.1.0-alpha.7] - 2026-12-30

### Changed

- The dashboard is gnocchi 0.1.0-alpha.16. An empty address field of an upstream key shows the address that the provider uses, and a Codex or xAI key without one is stored with it.

### Fixed

- Antigravity accounts list and route only built-in models that their upstream account can use once model discovery succeeds. (#149)
- Provider API keys accept pasted endpoint URLs as base URLs without appending the endpoint twice. (#148)
- Claude Messages requests omit unavailable tuning controls and adapt thinking to the upstream model. They preserve supported effort settings and treat null Chat sampling controls as unset. (#150)
- Refusals name unsupported output parameters in the client API's error format. (#150)
- A Gemini client can continue a conversation with a GPT or other Responses model. Its answers no longer hold an empty thought part, which the next request was refused for. (#152)
- Codex API-key sources no longer add the image generation tool to requests that omit it. (#144)
- Chat and Claude clients can send tool results back to Gemini through the Interactions API. (#145)
- Configured model aliases use their upstream model's supported reasoning efforts. (#147)
- Translated non-streaming Chat completions include `message.content: null` when no text arrives and omit empty reasoning text. (#147)
- Use the price a model maker lists under the requested model ID, even when resellers use that ID for different models. (#143)
- Meta answers whose encrypted reasoning differs between two events of one stream are no longer refused. (#151)
- Answers of Meta's API, and of any Responses provider that writes its timestamps as decimals, are no longer refused. Clients receive whole seconds. (#146)
- Meta requests omit replayed reasoning items that have no reference or content. (#146)

## [0.1.0-alpha.6] - 2026-12-30

### Changed

- The dashboard is gnocchi 0.1.0-alpha.15. When a passkey is not made, it says the reason that the browser or the password manager gave. Testing an account suggests models that arrive after a name is typed.
- Use OpenAI's published rates for GPT Image 2.5 and 2.6 Flare and Sunburst when the price lists have no rates for them. (#141)
- Remove GPT Image 1.5 from the built-in Codex models and direct image routes. (#141)

## [0.1.0-alpha.5] - 2026-12-30

### Fixed

- The dashboard is gnocchi 0.1.0-alpha.14. Bitwarden no longer turns off its menu with "This page is interfering with the Bitwarden experience" while a key or password is typed in a dialog.
- To add or delete a passkey, a password manager now fills in the saved management key instead of offering a generated password.

## [0.1.0-alpha.4] - 2026-12-30

### Fixed

- The dashboard is gnocchi 0.1.0-alpha.13. It shows the header "Failure rate" of the usage table in full.
- Inline audio works with an OpenAI API key on the official hosts, including the regional ones. It is sent in the form they accept. (#137)
- When Claude refuses a request and says why, Responses clients now receive the category and the explanation in `response.error`. (#137)
- Gemini server-tool signatures no longer attach to client function calls, and a tool-context refusal clears the affected replay entry. (#138)
- Google Vertex requests keep native thought signatures and replace or drop wrapped signatures that the endpoint rejects. (#138)
- Gemini Responses preserve thought signatures on the text and reasoning next to server tools, so the next request sends them on the right parts. (#138)
- When a provider no longer extends a sign-in, cooker renews it about 15 times in its last four days instead of every 30 seconds. Each renewal waits half of the time left, also after a restart. (#135)

## [0.1.0-alpha.3] - 2026-12-30

### Fixed

- Long Codex conversations now finish even when the final event contains a large usage breakdown. Responses clients receive the breakdown, and the reported tokens count toward costs and key limits. The usage of an answer with very long `logprobs` is no longer lost either. (#133)

## [0.1.0-alpha.2] - 2026-12-30

### Added

- The dashboard is gnocchi 0.1.0-alpha.12. It shows Codex credits, plans and more limits, spends usage resets, tests an account, edits its proxy, prefix, headers and excluded models, and shows both steps of a sign-in.
- Management API 0.18 can test a credential with one billable text request, even during cooldown. Tests use chat models only, retry once after a 401 if token refresh succeeds, and hide both old and new tokens in errors. (#128)
- Credential lists, details and test results show a Google verification link when Antigravity asks the operator to verify the account. (#128)
- Management API 0.18 shows a credential's prefix, excluded models, proxy setting and header names on read and edit. You can keep masked values without downloading the credential document. (#128)
- The credential model list now includes excluded models and marks each model with `excluded` and `testable`. It omits models unavailable on the account's plan. (#128)
- Credential and configuration reads show the proxy address and user name but hide the password. Enter the password again if you change the scheme, user name, host or port. (#128)
- The server rejects proxy URLs with a path beyond `/` to prevent password disclosure. Credential uploads reject masked proxy passwords. (#128)
- A failed proxy connection now names the proxy as the cause without revealing its credentials. (#128)

### Fixed

- A request that cannot be read back while the server's stream memory is short now gets 503 with `Retry-After` instead of 500. (#130)
- Clients get the upstream's reason when it rejects a request after starting the answer, including on Antigravity streams. Account and service errors stay generic after the answer starts. (#126)
- Failed attempt logs show the upstream error code and type, not its message. (#126)
- Long conversations can use more of the server's stream memory. If a request still exceeds its own limit, cooker returns 413 and asks you to shorten the conversation. A temporary shortage still returns 503 with `Retry-After`. (#129)
- Requests continuing the same stored response no longer share one allowance for rebuilding its history. If the server lacks space to read a stored record, it returns 503 with `Retry-After` instead of 500. (#129)
- The error log now records refused Responses WebSocket turns, including the reason for storage refusals. (#129)

## [0.1.0-alpha.1] - 2026-12-29

The first release. It is tested against simulated providers, not yet with real accounts.

### Added

- One address for the OpenAI Chat Completions and Responses, Anthropic Messages and Gemini protocols, with translation between them, over HTTP, server-sent events and WebSocket. OpenAI Realtime calls work over WebSocket and WebRTC.
- Accounts: Claude, Codex, Antigravity, GitHub Copilot, Kimi, xAI, Devin and Meta by sign-in, and Vertex AI by service account.
- API keys for Claude, Codex, Gemini, Vertex AI, xAI, Meta and OpenAI-compatible services.
- Client keys with an expiry, an off switch, allowed models, a rate limit, and a limit in tokens or US dollars.
- Routing with five strategies, session affinity, model aliases, fallbacks, and a cooldown for accounts that reach a limit.
- Usage and estimated cost by model, account and client key, with prices from models.dev or your own.
- The gnocchi dashboard, a management API under `/admin/v0`, and sign-in with a password or a passkey.
- A Docker image for amd64 and arm64.

### Known limits

- Claude sign-in has not been tried with a real account.
- With a limited client key, a Realtime session does not answer speech by itself. The client sends `response.create` for each reply.
- cooker needs Linux 5.14 or newer.

[Unreleased]: https://github.com/prep-cook/cooker/compare/v0.1.0-alpha.11...HEAD
[0.1.0-alpha.11]: https://github.com/prep-cook/cooker/compare/v0.1.0-alpha.10...v0.1.0-alpha.11
[0.1.0-alpha.10]: https://github.com/prep-cook/cooker/compare/v0.1.0-alpha.9...v0.1.0-alpha.10
[0.1.0-alpha.9]: https://github.com/prep-cook/cooker/compare/v0.1.0-alpha.8...v0.1.0-alpha.9
[0.1.0-alpha.8]: https://github.com/prep-cook/cooker/compare/v0.1.0-alpha.7...v0.1.0-alpha.8
[0.1.0-alpha.7]: https://github.com/prep-cook/cooker/compare/v0.1.0-alpha.6...v0.1.0-alpha.7
[0.1.0-alpha.6]: https://github.com/prep-cook/cooker/compare/v0.1.0-alpha.4...v0.1.0-alpha.6
[0.1.0-alpha.4]: https://github.com/prep-cook/cooker/compare/v0.1.0-alpha.3...v0.1.0-alpha.4
[0.1.0-alpha.3]: https://github.com/prep-cook/cooker/compare/v0.1.0-alpha.2...v0.1.0-alpha.3
[0.1.0-alpha.2]: https://github.com/prep-cook/cooker/compare/v0.1.0-alpha.1...v0.1.0-alpha.2
[0.1.0-alpha.1]: https://github.com/prep-cook/cooker/releases/tag/v0.1.0-alpha.1
