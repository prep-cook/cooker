Fixed

- Automatic caching respects the durations you specify. When you request only five-minute caching, the proxy no longer adds one-hour cache writes.
- Automatic caching counts the request-wide setting toward the four-breakpoint limit, skips blank text and respects narrower cache scopes.
- When preparing requests for Anthropic, the proxy removes empty text blocks and assistant turns left empty by their removal, even after payload overrides. It keeps whitespace and leaves official client passthrough unchanged.
- Token counts now use the same payload rules, system-turn checks and thinking history policy as generation.
- When preparing advisor requests, the proxy removes the thinking suffix from the nested model name.
