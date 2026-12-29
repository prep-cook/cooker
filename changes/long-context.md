Fixed

- Long conversations can use more of the server’s stream memory. If a request still exceeds its own limit, cooker returns 413 and asks you to shorten the conversation. A temporary shortage still returns 503 with `Retry-After`.
- Requests continuing the same stored response no longer share one allowance for rebuilding its history. If the server lacks space to read a stored record, it returns 503 with `Retry-After` instead of 500.
- The error log now records refused Responses WebSocket turns, including the reason for storage refusals.
