Added

- Copilot accounts can serve Responses and Messages models as well as Chat Completions models. The proxy prefers the client's protocol when available.
- The proxy reads each Copilot account's model list at sign-in, on token renewal and every three hours. It skips expired tokens and retries failed reads after five minutes, keeping the last list or the bundled models until the first successful read.
- Copilot Messages requests respect adaptive thinking and non-streaming output limits. The proxy adds cache breakpoints when the request has none.
