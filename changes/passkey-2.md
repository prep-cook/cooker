Changed

- The database schema is 5, with a table for the dashboard's passkeys; no sign-in uses it yet. A database or backup with schema 4 is refused and left unchanged. Export the configuration with the old version (`config export --secrets`), import it into a new database and connect the accounts again; see `docs/BACKUP-RESTORE.md`.
