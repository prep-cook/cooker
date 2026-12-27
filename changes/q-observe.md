Changed

- With `observability.logs.request-log` on, the log now says once why no request record is kept: the failed operation, the kind of error and the operating system's error code.
- `request-log` no longer stops the `error-*.log` files, so a failed request on a route without request records still leaves a file. To write none, set `logs.error-logs-max-files: 0`.
- A build without the `pprof` feature, including the Docker image, no longer opens the debug listener; `observability.pprof.enable` logs a warning. The listener no longer serves the Go runtime profile routes.
- Usage records now carry only `request_id`, `tokens.cache_read_tokens` and `public_route` in place of `trace_id`, `tokens.cached_tokens` and `alias`. Without a configured route, `public_route` contains the model name.
- Internal clean-up: an unused second writer of request records, an unused log hook and unused record vocabulary are removed.
