# cooker documentation

If you are new to cooker, start with [Getting started](GETTING-STARTED.md).

| Page | Purpose |
|---|---|
| [Getting started](GETTING-STARTED.md) | Install cooker, write a first configuration, connect an account and a tool, and run it safely |
| [Use it with your tools](CLIENTS.md) | Claude Code, Codex CLI, Gemini CLI, Amp, OpenCode, Cursor, Cline, Zed and other clients, plus the SDKs |
| [Several accounts](MULTI-ACCOUNT.md) | Routing strategies, session affinity, cooldowns, the quota view, per-account proxies, remote access |
| [Configuration](CONFIGURATION.md) | SQLite, resource administration, the YAML shape, safe backup |
| [Providers and models](PROVIDERS.md) | Provider API key entries, model aliases, error rules and payload rules |
| [State and concurrency](STATE-AND-CONCURRENCY.md) | For contributors: who owns each piece of state, what guards it and what a crash leaves |
| [Decisions](DECISIONS.md) | For contributors: what was decided and why, and what is open |
| [Management API](API.md) | The `/admin/v0` routes and the condition each write names |
| [Install](INSTALL.md) | Building from source, the Docker image, running as a system service |
| [Back up and restore](BACKUP-RESTORE.md) | Backups of the configuration, the accounts and the usage counts |
| [Run the live check](LIVE-CHECK.md) | Check a running server before tagging a release or after an update |
