Security

- A trusted proxy whose forwarding header names no address is no longer treated as the proxy's own, possibly local, address: the client counts as remote. `X-Real-IP` is read only when no `X-Forwarded-For` is sent.
- Model catalog downloads follow a redirect only to the origin of the configured source or of a built-in catalog.
- A Codex client catalog with an oversized model template is refused, and the catalog in use is kept.
- Listing many or unusual model IDs no longer costs quadratic time, and IDs that catalog refreshes replaced no longer accumulate in memory.
- `artificial-analysis.cache-file` is written only when it is a new `.json` file or an earlier benchmark cache.
- The usage queue holds at most 128 MiB, dropping the oldest records, and client-written text in a record is cut at 1 KiB.
