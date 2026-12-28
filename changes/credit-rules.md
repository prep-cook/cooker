Fixed

- Antigravity retries with credits only on accounts that exhausted their quota for the requested model. Short rate limits and challenge pages never trigger payment. A stop rule ends paid retries.
- A 503 or a shorter rate limit on a paid retry no longer prevents later requests from using credits while the quota remains exhausted.
- Model aliases report the earliest cooldown when every model in the pool is cooling down. A late failure without its own cooldown no longer clears a quota cooldown.
- With `save-cooldown-status` enabled, cooldowns forced by error rules survive a restart even when `disable-cooling` is on.
- Model routers skip zero-weight keys under weighted round-robin and remember successful fallback models even without benchmark scores. When a session keeps an unrated model, the router still ranks fallbacks by the request’s requirements.
