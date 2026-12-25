Fixed

- The access log shows the path of a request that has a query, instead of `<redacted url>`. The query itself is not logged.
- After "delete logs" (`DELETE /admin/v0/logs`), the running log file no longer starts with NUL bytes.
