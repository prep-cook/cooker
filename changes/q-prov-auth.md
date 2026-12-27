Fixed

- Kimi and xAI now recognise refused refresh tokens. A scheduled refresh asks for a new sign-in only when the provider gives a definitive reason.
- Kimi sign-in retries interrupted polls and slows down when requested, without extending the device code’s lifetime.
- Kimi, xAI, Meta and AI Studio now honour `Retry-After` on rate limits. A shorter header no longer overrides a longer provider cooldown. A model’s 429 no longer puts sibling models on cooldown for Gemini, Vertex, AI Studio or Antigravity.
- Vertex uses the global endpoint for `Global`. Replacing a service account key with `--vertex-import` keeps the account disabled if it was disabled and preserves its settings. Imports require a string project ID. Management imports default to `us-central1` even when replacing a key.
- Vertex token exchange failures report the HTTP status or failure category without exposing the response body.
- Credential uploads now decode filenames split across encoded header parameters. Debug logs distinguish connection failures and timeouts without printing upstream errors.
- Provider code shares login, replay and parsing helpers. AI Studio sends relay frames without cloning the payload.
