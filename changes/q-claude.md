Fixed

- Claude date reminders use the configured IANA time zone. cooker rejects unknown zone names when it loads the configuration or accepts a credential.
- `--claude-login` reports the operating system error when it cannot open a callback port and reserves exit code 13 for a busy port.
- The private headers `x-ck-claude-workload` and `x-cliproxy-request-type` no longer set billing or cache telemetry fields.
- AI Studio uses the shared client format reader. Claude reuses the request configuration, avoids unnecessary session body copies and compares cached turns outside the shared lock.
