Fixed

- A very small `server.max-request-body-bytes` no longer locks you out of the setting: for the management API the limit is never below 1 MiB, so the dashboard can raise it again.
