Changed

- The dashboard's session cookie and the cookie of a passkey sign-in are sent only to the management API: their `Path` is `/admin/v0` below the directory the dashboard is served from, such as `/router/admin/v0`. The dashboard still names that directory when it signs in.
- An unknown path below `/v0/management` answers 404 like any other unknown path, without asking for the management key.
