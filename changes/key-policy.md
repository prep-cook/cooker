Added

- A client key can be held to some models with `models`, a list of names and `*` patterns. Any other model gets 403 `API key may not use model X`, and the key's model lists leave it out.
- `max-concurrent-requests` and `requests-per-minute` limit how many requests a client key may have under way and begin in a minute. One more gets 429; past the minute limit `Retry-After` says when to try again.
