Fixed

- `routing.strategy: soonest-reset` ranks accounts by the usage windows the upstream last reported again. It had ranked every account as unknown.
- Kimi's `Msh-Request-Timestamp` and `Msh-Request-Signature` headers reach the client again when `passthrough-headers` is off.
- Inference responses, including errors after an account was selected, carry `X-Ck-Trace-Id` again. An upstream header with the same name does not replace it.
- `/v1/responses` accepts a stored `prompt` without `model` again and sends it only to Codex and OpenAI accounts. Without an available account, the response is 400.
- `/v1/responses` over HTTP rewrites orphan delegation items and Codex multi-agent tools again for every provider, as the WebSocket route does.
- Usage records of Gemini routes name the endpoint `/v1beta/models/*action` again.
