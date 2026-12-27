Added

- `GET /v1/key/usage` tells the holder of a client key where the key stands: whether it is served, what is left of its limit, when the limit resets and when the key expires. A key that is disabled, expired or at its limit gets the answer too. Ten refused lookups within a minute hold an address off until the minute has passed.
- `access.show-account-quota`, off by default, adds what the signed-in accounts of each provider have left, without naming the accounts or their number.
