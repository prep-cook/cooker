Fixed

- When an upstream answers 401 on an OAuth credential, the gateway refreshes the credential once and sends the request again before trying another credential. Concurrent requests share the refresh, and a client that disconnects does not lose the new tokens. If the refresh token is refused too, the credential is not used again until its tokens change.
- A credential that cannot be sent with yet, such as a new Claude login without its account identity, is prepared before the first request uses it.
- A token refresh that was saved while a configuration change was being recovered is no longer reported as failed.
