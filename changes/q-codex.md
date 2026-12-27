Fixed

- CLI Sign in with ChatGPT binding refuses tokens from a different account, fills a missing account ID when available, and preserves large numbers in the credential file.
- Codex reasoning replay caps stored payloads at 64 MiB and clears expired entries during use.
- Share execution, multipart, credential-writing and quota helpers, reuse Codex config settings, and remove unused upstream WebSocket controls without changing served interrupts.
