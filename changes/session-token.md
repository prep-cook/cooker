Security

- The dashboard's session cookie alone no longer opens the management API. A browser sends the cookie to every service on the same host, whatever the port, so another service there could use it. Signing in, with the key or a passkey, now also answers a `dashboard_token`, and every request with the cookie has to carry it in `X-Ck-Dashboard`; without it the answer is 401, which does not count toward the ban.
- The management API is version 0.12: `POST /admin/v0/session` and `POST /admin/v0/session/passkey/finish` answer 200 with `dashboard_token` in place of 204. It needs a dashboard built for that version.
