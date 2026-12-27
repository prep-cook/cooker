Changed

- `cooker discover` is the one way to scan the local network. It appears in `cooker --help`, and the `--discover*` flags are gone.
- A scan takes its interface filters from `--include` and `--exclude` only, not from `config.yaml`. The tip for an empty scan names `server.discovery.enabled`.
- `.env` expands no variables and rejects the whole file if a value contains a NUL byte.
- With `CK_DEPLOY=cloud`, a start without a configuration stores nothing, so adding the file and restarting imports it.
- Codex and Claude logins from the command line use `requests.proxy-url`.
- `config import` is refused by a server that runs a different management API version.
- Terminal UI: credential action results stay on screen even if the list fails to reload. Refused refreshes, sign-in callbacks and deletions say why.
- Terminal UI: client access keys are listed by ID, the dashboard card says `Client Access Keys`, and Meta API keys appear.
- Terminal UI: the remote log view keeps lines that arrive between reads. Turning file logging off and on no longer duplicates lines. You can save a large credential priority again.
- The terminal UI and LAN discovery are documented in the configuration guide.
- Internal: the HTTP layer stack lives in the server crate, both management clients share one transport, and unused code, translations and old comparison tests are removed.
