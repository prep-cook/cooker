Fixed

- With `oauth.providers.antigravity.antigravity-credits` on, a Claude request that ends on quota, or finds every login cooling, is tried once more per Antigravity login with Google One AI credits.
- A Responses request that says `"background": false` is served again instead of refused.
- `POST /v1/responses/compact` no longer shows `background: true` in its answer; it always answers in the request.
- The log again says when reasoning from another account is withheld from an upstream.
- A reasoning level a configured model's `thinking.levels` does not list snaps to the nearest listed one on a direct request too, not only behind a model router.
