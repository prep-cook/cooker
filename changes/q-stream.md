Fixed

- A model Codex has no template for is listed with its own context window, not the generic template's.
- `GET /v1/models` shows the context length and input and output types of a model where the registry or your configuration has them.
- A failed or panicking stream maintenance round is logged.
- The cooldown writer pauses for one second between saves during normal operation. Other database writes can still wait for a save in progress.
- A failure to lock the configuration database now says so.
- The configuration database schema is now 8. Cooker refuses earlier database schemas. Export the configuration with the older build and import it into a new database.
- Internal: unused stream metrics, APIs and database state are removed.
