Security

- A client can no longer exhaust the server's memory with long session ids: every reasoning replay cache keys its entries by a digest of the session, and counts keys as well as content toward its byte limit. The Antigravity replay ledger now has a total limit of 256 MiB.
- Restoring reasoning into a long history no longer takes time that grows with the square of the request. An Antigravity request whose stored history would still take excessive work to replay is refused with a 400.
