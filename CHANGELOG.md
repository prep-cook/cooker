# Changelog

User-visible changes of cooker, newest first. An alpha version may change the API, the settings and the stored data without a migration.

## [Unreleased]

Entries live in [changes/](changes/) until release.

## [0.1.0-alpha.16] - 2027-01-02

### Changed

- Opening the server's address in a browser leads to the dashboard. Before, it showed a line of JSON, and the dashboard needed `/management.html`. (#257)

### Fixed

- Responses conversations can continue with `previous_response_id` after a web search, a generated image or a refusal. (#262)
- Responses conversations can continue with `previous_response_id` when messages or tool results contain images, files or audio. (#260)
- A web search requested in the Responses, Chat or Messages format now reaches Gemini models under an API key, with the sources in the answer. Google offers it on paid plans only; with a free key such a request answers 429. (#263)
- Requests blocked only by unpaid upstream bills now return 402 with the provider’s message instead of asking clients to retry. (#261)
- Image models that a key group names with a prefix, such as `codex/gpt-image-2.6`, are now shown as image models, so clients no longer offer them for chat. (#259)

## [0.1.0-alpha.15] - 2027-01-02

### Changed

- The dashboard is gnocchi 0.1.0-alpha.21. It shows an account's plan in full, edits a payload rule in its place, names the setting that the server refused, and proposes a model that fits the tool on the setup page.

### Fixed

- A very small `server.max-request-body-bytes` no longer locks you out of the setting: for the management API the limit is never below 1 MiB, so the dashboard can raise it again. (#250)
- A model that no usable key or account offers any more is answered with 404 and the provider's message on every request. After the first one cooker answered 503 with a retry time of hours. (#253)
- With a Claude or Gemini API key, the model lists give the context window and output limit that the provider reports for your key. Built-in numbers hid them: `claude-sonnet-4-6` was listed with 200,000 input tokens instead of 1,000,000. (#252)
- The model lists say that `gpt-image-2.5` and the `gpt-image-2.6` models write pictures, and that `grok-stt` reads audio. Clients that leave out models without text output no longer offer the picture models for chat. (#249)
- A refused configuration write names the field for every setting that the server checks itself: upstream timeouts, trusted proxies, Realtime limits, the Codex live relay, model files, the model catalog and load balancers. Before, the answer said only that the configuration is invalid. (#254)
- Kimi and other models that are not from OpenAI answer requests with a system prompt when they are reached through a relay under a Codex API key. cooker sent them the role `developer`, which they refuse. (#248)

## [0.1.0-alpha.14] - 2027-01-02

### Changed

- Requests to Grok with `stop`, `seed`, a presence or frequency penalty or `logit_bias` are answered instead of refused. xAI ignores these settings, so they are left out, as for GPT models. (#245)

### Fixed

- Gemini models on Antigravity now receive your output token limit, capped at the model's maximum. (#240)
- Antigravity now receives text from Messages documents and HTTP or HTTPS links to images and PDFs from Messages and Chat Completions. Messages also forwards these links in tool results. (#241)
- Long Codex conversations on Claude models can be compacted: a `compaction_trigger` no longer gets a 400 with an Anthropic key or sign-in. Claude 4.5 and older, which Anthropic cannot compact, get a summary instead, also at `/v1/responses/compact`. (#244)
- A `codex` key at a relay sends `instructions` only when the client does. Kimi models behind a relay refused the empty field. (#232)
- `/v1/responses/compact` with a Codex API key also works at relays without that endpoint, and with models for which OpenAI's own endpoint fails. (#243)
- Chat requests sent directly to DeepSeek now honor `max_completion_tokens`, even when the request also includes `max_tokens`. (#237)
- PDF and other file data sent in Messages or Gemini format, also inside a tool result, now works with GPT and Grok models. They refused it because it had no file name. (#234)
- Messages and token counting now accept documents containing text and image blocks. Chat providers receive plain-text documents as text instead of files, including in tool results. (#242)
- Extending a video works with a signed-in Grok account. The request went to an address that has no video extension and answered 405. (#233)
- Grok now accepts JSON mode from Chat, Responses and Gemini clients. (#239)
- An OpenAI API key no longer lists `gpt-live` models. They take neither text requests nor the Realtime WebSocket, so a request to one always failed. (#235)
- Codex search uses the server's Codex identity for non-Codex clients. If upstream web protection refuses a Codex request with an HTML 403 block page, cooker returns a short message without putting the account on cooldown. (#238)

## [0.1.0-alpha.13] - 2027-01-02

### Fixed

- Meta accounts can compact long Responses conversations without upstream compaction support. (#230)
- Transcriptions with `grok-stt` work without a `language`; xAI answered them with 400. (#227)

## [0.1.0-alpha.12] - 2027-01-02

### Added

- The limits of signed-in Antigravity, xAI and Kimi accounts are read in the background while an account is in use, at most every 15 minutes, and come with the account list. `oauth.auto-quota: false` turns this off; a reading by hand still works. (#224)
- Translated Chat completions report upstream cache-write token counts in `usage.prompt_tokens_details`, including in streamed usage. (#192)
- Claude keys at Anthropic-compatible addresses forward token counts upstream and leave out `max_tokens` when neither the client nor the model supplies a limit. (#212)
- `GET /v1/models` names the reasoning levels of each model in `thinking.levels`, in the OpenAI and the Anthropic format. (#225)
- Responses, Messages and Gemini clients can count input tokens through Codex keys on the OpenAI API without spending client-key quota. (#209)
- Codex and other Responses clients can compact conversations with DeepSeek and with `claude` keys at an address of your own. The conversation can then continue with any model. (#218)
- Count the input tokens of Grok models on the Claude, Gemini and Responses count routes, for xAI sign-ins and API keys. (#189)
- xAI sign-ins accept model aliases from their upstream directory without listing them. (#191)
- Transcribe audio with xAI on `POST /v1/audio/transcriptions` using `grok-stt` or a supported OpenAI transcription model name. (#187)
- Codex can compact conversations on Grok over HTTP using xAI's native compaction endpoint. (#184)
- Use Grok voice on the Realtime WebSocket with a Grok sign-in or an official xAI API key. (#186)

### Changed

- Claude, OpenAI and Gemini API keys on official endpoints list and route only models their own keys can use once model discovery succeeds. (#204)
- Ignore malformed model entries, keep new Gemini models limited to chat and image generation, and warn once per credential when model discovery fails until it succeeds again. (#204)
- Codex and xAI sign-ins now list and route models by account availability. API keys keep their configured models. (#185)
- Meta API keys and sign-ins with minted keys list and route only the models their keys can use on Meta's official endpoint. (#208)
- Claude, Codex, Gemini and Meta API keys at an address of your own serve the models that address lists, also DeepSeek's Anthropic-compatible address. Without a list there they keep the built-in models; name the models in the entry instead. (#220)
- A WebSocket client that leaves without a close frame is logged as information, no longer as a warning. (#219)

### Fixed

- Count Responses input tokens on Antigravity using the upstream counter, including instructions, tools and conversation history. (#198)
- Ignore metadata-only stream events with an empty response object on Antigravity, Gemini API, and Vertex routes. Chat streams now finish normally instead of emitting an error and temporarily marking the model unavailable. (#194)
- Tool calls without upstream IDs no longer reuse IDs across turns in Responses, Chat Completions, or Messages. Responses also assigns unique IDs to output items that lack them. (#217)
- Translated Chat streams number tool calls consecutively from zero, even when reasoning or a server tool comes before or between calls. (#195)
- You can switch to Claude after another model searches the web without Claude rejecting the conversation for missing or empty search references. (#206)
- Claude now receives web search requests from Responses, Chat Completions and Gemini clients and returns search citations in the client’s format. (#202)
- Compatible endpoints must opt in to hosted web search. Null domain filters leave the search unrestricted. The proxy rejects invalid filters and conflicting tool names. (#202)
- Responses streams the search action from the first event, marks interrupted searches as failed and sends citations in index order. (#202)
- Chat Completions links web citations to the cited text with character offsets. (#202)
- Gemini links sources to the cited text even when the answer spans several stream chunks. (#202)
- Conversations with tool calls continue with DeepSeek's Anthropic-compatible address, whichever protocol the client speaks. Reasoning effort, thinking switched off and hosted web search work there too. (#216)
- Context compaction works on ChatGPT sign-ins again, and Responses clients can replay compaction items without an added status field. (#188)
- Reasoning requests use the nearest effort the destination supports, or the model's default when the effort name is unknown. (#205)
- Compatible models without declared reasoning levels keep standard effort values, including `none`. (#205)
- Native Messages requests keep supported Claude effort values and their manual thinking budgets. Chat requests also normalize nested `reasoning.effort` values, and `auto` uses the destination model's default. (#205)
- An unreadable successful upstream response fails the request without putting its account or model on cooldown. (#196)
- Conversations with tool calls continue with DeepSeek when the client does not send the earlier reasoning back. (#211)
- xAI, Kimi, and Copilot device sign-ins keep polling after connection failures, server errors, and rate limits without a recognized OAuth response. (#207)
- A Gemini model that Google withdrew leaves the model list after its first refusal. Google's own list still names it. (#221)
- Gemini clients receive web citation URLs from Grok answers that use hosted web search. (#199)
- Image requests on a ChatGPT sign-in work again: when `gpt-image-2-base-model` is unset they run on `gpt-5.6-luna`, and that model's tokens are priced. (#182)
- Responses streams close each Claude message before the next tool call or reasoning item. Text after a call starts a new message, in the same order as in buffered answers. (#222)
- Gemini replies translated from Chat put reasoning before the answer in buffered responses and keep streamed reasoning in arrival order. (#222)
- Cross-protocol answers no longer include foreign response fields. Messages clients receive native-shaped web search tool blocks and citations from Responses upstreams. (#210)
- Messages clients receive web search sources when a Responses upstream provides them, without empty search blocks for page opens or text lookups. (#210)
- A Claude client that uses GPT or Grok keeps the reasoning of earlier turns, as long as the next request goes to a model of the same maker. (#197)
- Codex and xAI retry once without unreadable reasoning when the conversation can continue without it. (#203)
- Renew token tells you to sign in again when the credential cannot be renewed. (#200)
- A conversation too long for a Grok model is refused with the error clients know (`context_length_exceeded`, `prompt is too long: N tokens > M maximum`), so they can shorten it and go on. (#183)
- A Grok account out of credits is set aside for 30 minutes as used up, and the next account is tried. (#183)
- Grok answers that search the web more than once arrive instead of failing with a 502 error. (#181)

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

[Unreleased]: https://github.com/prep-cook/cooker/compare/v0.1.0-alpha.16...HEAD
[0.1.0-alpha.16]: https://github.com/prep-cook/cooker/compare/v0.1.0-alpha.15...v0.1.0-alpha.16
[0.1.0-alpha.15]: https://github.com/prep-cook/cooker/compare/v0.1.0-alpha.14...v0.1.0-alpha.15
[0.1.0-alpha.14]: https://github.com/prep-cook/cooker/compare/v0.1.0-alpha.13...v0.1.0-alpha.14
[0.1.0-alpha.13]: https://github.com/prep-cook/cooker/compare/v0.1.0-alpha.12...v0.1.0-alpha.13
[0.1.0-alpha.12]: https://github.com/prep-cook/cooker/compare/v0.1.0-alpha.11...v0.1.0-alpha.12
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
