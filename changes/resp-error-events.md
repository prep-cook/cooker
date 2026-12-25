Fixed

- `SUBSCRIBE errors` on the RESP listener receives an event for each recorded failure of an upstream attempt again, with the credential's state after it. An attempt that was cancelled, that a token refresh made good, or whose credential was replaced or deleted meanwhile sends nothing, and a new subscriber gets no earlier events.
