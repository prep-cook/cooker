Fixed

- Configuration writes and validation name the missing certificate or key path when TLS is enabled.
- Restart removes the database's abandoned snapshots before publishing a new one.
- A delayed save cannot restore a client key's count after a reset.
- Reimporting a client key with surrounding spaces keeps its count. Reimporting the same management password keeps dashboard sessions open.
- Recovering a credential deletion removes the account from the running server.
- Two browser tabs can start passkey sign-in at the same time.
