Fixed

- A conversation too long for a Grok model is refused with the error clients know (`context_length_exceeded`, `prompt is too long: N tokens > M maximum`), so they can shorten it and go on.
- A Grok account out of credits is set aside for 30 minutes as used up, and the next account is tried.
