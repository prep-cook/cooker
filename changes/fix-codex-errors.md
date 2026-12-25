Fixed

- A Codex account that reports it is out of quota or credit, or has used up its subscription sharing limit, now rests as a whole until the reset time it names; its other models are no longer still tried.
- A Codex turn rate limit now rests only that model for as long as `Retry-After` asks.
- A request that Codex refuses under a content, biology or misuse policy now gets a 400; it is no longer retried on other accounts and no longer rests the account.
- A long Codex WebSocket turn during which the upstream only sends heartbeats is no longer cut off, and a turn on a reused socket gets the full wait.
- Headers that Codex nests inside an error event or an HTTP error answer are no longer passed to the client or written to the request log in that error body.
- A Codex error event with the code `invalid_prompt` now gives a 400.
