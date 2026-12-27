Fixed

- Stream store startup errors point to `XDG_RUNTIME_DIR`, and the documentation lists the limits the server actually uses.
- Use `match-regex` for regular expressions in request-scoped error rules. The provider reference no longer lists WebSocket support for Meta keys.
- Corrected backup, administration and contributor instructions.
- Consolidated JSON readers and validators, moved shared test fixtures out of the user docs, and added the login harness to the CI check lane.
