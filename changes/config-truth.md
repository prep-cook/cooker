Fixed

- A proxy address that is not usable (`requests.proxy-url`, a provider's or key's `proxy-url`, a credential's `proxy_url`) is refused when written or imported. One already stored now fails the requests that would use it; before, they went out without the proxy.
- Ports outside 0 to 65535 (0 is unset) and durations the server cannot read are refused with 400 and the field's pointer.
- A client key that another entry holds is refused with 409 `duplicate_key`; one with spaces or control characters with 400 `invalid_value`.
- Stored values of these kinds still load, and other settings can still be changed.
- A config file that repeats a client key still starts and imports; the key is stored once.
- Management API 0.10: client-key resources answer `masked_key`, and provider resources answer `keys[].masked_key`.
