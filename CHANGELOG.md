# Changelog

User-visible changes of cooker, newest first. An alpha version may change the API, the settings and the stored data without a migration.

## [Unreleased]

Entries live in [changes/](changes/) until release.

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

[Unreleased]: https://github.com/prep-cook/cooker/compare/v0.1.0-alpha.1...HEAD
[0.1.0-alpha.1]: https://github.com/prep-cook/cooker/releases/tag/v0.1.0-alpha.1
