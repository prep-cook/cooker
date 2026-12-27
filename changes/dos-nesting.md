Security

- A request body with more than 128 nested arrays and objects is refused before any rewrite reads it. Such a body could overflow a worker's stack and stop the server when `client.codex.optimize-multi-agent-v2` was on. The answer is the 413 that other routes already gave.
- Realtime client secrets refuse a session nested that deep with a 400, and an upstream event or error body nested that deep is handled as invalid JSON.
- Requests with very many agent messages, delegation outputs or collaboration tools are rewritten in one pass instead of copying the whole body for each.
- The list of models is written into at most 16 `spawn_agent` tool descriptions of a request.
- A number used as a property name can no longer make the server write gigabytes of `null`.
- The summary of an upstream error reads at most the first 8,192 characters of its message, and shows nothing of a path or word that this limit cuts.
