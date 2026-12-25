Fixed

- While `observability.logs.request-log` is off, each failed inference request writes one `error-*.log` file again, listed and downloadable in the management API. It holds the time, request ID, method, route, status, elapsed time and, for each attempt, the provider, account, model, upstream status and error class. It no longer contains request or response text.
- `observability.logs.error-logs-max-files` takes effect again: that many of the newest files are kept, 10 by default or for a negative value. `0` now writes no file; it used to keep every file.
