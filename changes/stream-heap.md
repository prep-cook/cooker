Fixed

- Cached responses now share a metadata limit. When their indexes fill it, cooker evicts the least recently read responses instead of letting the cache exhaust container memory.
- Retrieving a stored response no longer evicts that response to rebuild its request. Streams use only the table space they need when the shared limit is tight.
