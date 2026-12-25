Fixed

- A Codex login no longer sends the same refresh token again when the answer to a token refresh is lost, times out, cannot be read or is a server error. The provider replaces the token on first use, and a second use could end the whole login. The refresh is repeated at once only when the connection to the provider was never made; otherwise it waits until the current access token has expired or is refused.
- A Codex login whose refresh token the provider refuses after its access token has expired is now shown as `unauthorized (refresh token invalid)` and is no longer tried again until you sign in again.
