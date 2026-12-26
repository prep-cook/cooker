Security

- A request that carries a credential no longer follows a redirect to another scheme, host or port. Before, only `Authorization` and cookies were removed, and keys in `x-api-key`, `x-goog-api-key`, `api-key`, another header named as a key, token or secret, or the URL went to the new host. The request now fails with 502, or moves on to another credential. Redirects within one origin, and those of requests without a credential, still work. If a provider redirects you to another host, set `base-url` to that host.
- A management key counts toward the ban while it is checked against `management.secret-key`, so a burst of wrong keys is banned after five, also while their checks run. At most five keys from one address are checked at once, and other requests wait for them.
- `X-Forwarded-For` behind a trusted proxy is read across all its lines, from the last one. Before, a client could send a first line of its own, and a proxy that adds a second line did not correct the address.
- The dashboard's files are sent with `Content-Security-Policy: frame-ancestors 'none'` and `X-Content-Type-Options: nosniff`, so no other page can show the dashboard in a frame.
