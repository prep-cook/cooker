Fixed

- An Anthropic key with no API credit left no longer fails the request: the next credential is tried.
- A token count refused with 405 or 501 no longer puts the model or the credential in cooldown.
- A Cloudflare 403 with "error code: 1010" no longer puts the credential in cooldown or retries the same request; other credentials are still tried.
- A Claude 429 for the Fable weekly limit no longer blocks the other models of the same credential when Anthropic sends no 5-hour headers.
