Fixed

- Once an upstream account and model has accepted a continued Responses conversation, other conversations on it can continue from stored responses at the same time. Before, they sent their full history while one was running.
- cooker remembers up to 4,096 upstream targets that confirmed a Responses reference. When the list fills, cooker forgets the oldest confirmation and checks that target again on its next continuation.
- A retry waits for the cooldown of the accounts the request may use. An account of a provider in `routing.providers.exclude` no longer ends that wait.
- The log names the storage error when client key usage cannot be saved, which is when keys with a token limit are refused.
- With `save-cooldown-status`, a cooldown of a whole account survives a restart when a model of the same account is cooling too.
- The upstream error reported for an unavailable model is the one that blocks it now, not an older one that has ended.
- Internal: one type describes a saved cooldown, and unused code, fields and comments of the selection and quota crates are gone.
