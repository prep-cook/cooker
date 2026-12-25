Fixed

- On a server without the observation directory, such as a binary install, `GET /admin/v0/logs/requests/{id}` answered `500`. It now answers `404` with `records_not_kept` when no log file has the id; a failure to read stored records stays `500`.
- `GET /admin/v0/logs/errors` listed nothing while `request-log` was on, although the files were there. It now lists them whatever the setting is.
- The version of `/admin/v0` is `0.9`.
