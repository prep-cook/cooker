Fixed

- Concurrent requests reuse frames and header slots freed by another request before evicting more responses.
- When tmpfs runs out of space, partially backed free frames no longer prevent eviction of an idle response.
- Reading a stored response when the stream pool is full returns 503 with `Retry-After` instead of 404.
- Stored compactions and WebSocket turns no longer appear as background responses or accept cancellation.
