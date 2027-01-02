Fixed

- Codex search uses the server's Codex identity for non-Codex clients. If upstream web protection refuses a Codex request with an HTML 403 block page, cooker returns a short message without putting the account on cooldown.
