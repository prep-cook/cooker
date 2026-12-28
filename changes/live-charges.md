Fixed

- Realtime charges each response once against the limit that admitted it, even when a call uses both a data channel and a sideband.
- Keys with a token or dollar limit keep speech detection but must send `response.create` for a reply. They can hang up after using their balance.
- A full stream pool, a full Realtime socket allowance or a missing turn price no longer consumes the key's requests per minute.
- Removing a sign-in closes its Realtime sockets. Key usage includes accounts available through Realtime model names.
