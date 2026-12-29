Fixed

- A request that cannot be read back while the server's stream memory is short now gets 503 with `Retry-After` instead of 500.
