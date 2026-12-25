Fixed

- An AI Studio stream no longer fails when the browser relay splits one event over several messages; the whole event reaches the client and its usage is recorded.
- When the AI Studio browser reports an error, answers with a failing status or disconnects before the answer ends, the request still fails, but the usage AI Studio had already reported is now recorded and charged. A stream cut inside its first event records none.
- A disconnect of the AI Studio browser no longer discards the oldest message still waiting to be read.
