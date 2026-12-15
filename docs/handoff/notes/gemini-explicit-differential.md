# Scoped Gemini explicit-parameter differential

The fixed Rust release `546ca49d` and candidate tree `2d46efd4` were run as real CLIs, with separate private ZFS state and read-only pinned executables. `gemini-explicit-2d46efd4.O32sSdsO/evidence/receipt.sha256` binds the synthetic driver, loopback wrapper and raw exit/log/commands. Both authenticated model lists returned 200, and both CLIs shut down with exit 0. No request reached a live upstream.

| Explicit client request | Baseline actual upstream | Candidate actual upstream | Client behavior in both |
| --- | --- | --- | --- |
| `generateContent?$alt=json` | Canonical `generateContent`, JSON, bare body `model` | Canonical `streamGenerateContent?alt=sse`, body `model` absent | HTTP 200, one JSON object, matching text, `STOP`, reported total 5 |
| `streamGenerateContent?alt=sse` | Canonical streamed SSE, bare body `model` | Canonical streamed SSE, body `model` absent | HTTP 200, two SSE frames, matching text, `STOP`, reported total 5 |

Each entry made exactly one mock request with matching contents. The synthetic upstream returned the legal JSON/SSE response for the action it actually received; it did not force one framing on both sides. Therefore these two client-facing cases match, but the outgoing provider wire does not. This does not certify external upstream behavior, quota persistence, other explicit or malformed query variants, or final-tree acceptance. The owner's fix scope remains no recognized explicit parameter; this comparison changes no behavior and does not reopen that ruling.
