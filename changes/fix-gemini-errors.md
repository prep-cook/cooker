Fixed

- When Gemini or Vertex reports an error inside a successful response, its status and error code are kept instead of becoming a 502, so a rate limit is treated as one.
- A rate-limited Gemini or Vertex request now waits for the delay Google asks for (`RetryInfo` or `Retry-After`).
- A native Gemini request that mixes function declarations with Google's built-in tools is no longer refused by the Gemini or Vertex upstream; a setting you send yourself is kept.
- Vertex service accounts in the `us` and `eu` multi-regions call the right host for generation, token counting and partner models.
