Security

- An open Realtime session, socket or WebRTC call, ends when its client key is removed, disabled or expired, or gets another value. A socket closes with code 1008.
- Each `response.create` in a Realtime session counts as a new request of its client key. At the key's token limit it gets an `error` event with the code `insufficient_quota`, past `requests-per-minute` one with `rate_limit_exceeded`, and the session stays open.
- The usage of a Realtime session is charged after each finished response instead of when the session ends.
- A WebRTC call whose client never opens the data channel is charged in full. A client that opens the channel and stops reading it ends the call after `realtime.write-timeout-seconds`.
- One client key may hold a quarter of `oauth.providers.codex.live-media-relay.max-sessions`, and at least one; its next call gets 429. A WebRTC offer with more than 32 ICE candidates gets 400.
- Of several usage reports in one OpenAI image stream the largest is charged. Before, the first one was.
- A deferred xAI image that fails is charged for the usage its poll reports.
