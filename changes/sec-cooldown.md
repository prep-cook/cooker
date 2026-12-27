Security

- A client can no longer put a shared account on cooldown by sending words that the upstream repeats in its error, such as `invalid_grant`, `model is not supported` or `401 unauthorized`. An account cools down by the status, by the code or type the upstream sets, or by a whole known message.
- An upstream error that only contains such words within a longer message now goes back to the client as its own request error, without trying another account.
- An AI Studio browser session can no longer fill the memory: a buffered answer is limited to 50 MiB, or 1 MiB for the model router's own requests, and the body of a refused request to 16 MiB.
- An AI Studio event that arrives in many small pieces no longer takes CPU time that grows with the square of its size.
- An AI Studio browser that closes its connection with the reason `replaced by new connection` no longer leaves an unusable account registered.
- A Codex account whose plan lacks the requested model still hands the request to another account.
