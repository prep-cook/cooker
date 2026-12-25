Fixed

- A login or import command that stores nothing now exits with a failure and prints the reason on stderr. `--vertex-import`, `--antigravity-login`, `--claude-login`, `--xai-login`, `--devin-login` and `--siwc-bind` previously exited with status 0.
- `--vertex-import` and `--siwc-bind` refuse an empty path; they started the server.
