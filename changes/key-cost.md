Added
- Limit a client key by US dollars instead of tokens with `limit.usd`. Keys with a dollar limit require both input and output prices. API 0.17 and `GET /v1/key/usage` report the count and limit under `tokens` or `cost_usd`.
- If the server cannot read a saved count, it logs the client key ID and starts that count at zero. Other keys keep their counts.
