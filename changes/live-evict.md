Fixed

- Slow requests no longer lose their answers or usage counts when other requests fill the stream pool. If the pool cannot admit a new request or Realtime session, cooker answers 503 `server_busy` with `Retry-After` before it contacts the upstream. A request that exceeds its own storage limit gets no retry advice.
