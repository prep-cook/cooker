Changed

- Settings that nothing read are now refused as unknown: `quota-exceeded`, `routing.session-affinity-rebind-on`, `client.codex.web-search-result-cache`, `server.github-token`, `management.disable-auto-update-panel`, `management.panel-github-repository`, `multimedia.video-result-auth-cache-ttl`, `oauth.settings`, `upstream.codex.response-steering` and `upstream.claude.session-date-pin-days`.
- Also refused: `anthropic-beta-strip`, `anthropic-beta-append`, `inject-diagnostics` and `client-request-id` under `upstream.claude.header-defaults`, `experimental-cch-signing` on Claude keys, and `alpha-search` and `disable-codex-cloaking` on xAI and Meta keys, and `websockets` on Meta keys.
- The TUI shows what the server does with an unset setting: routing strategy `random`, usage statistics and file logging off, 10 error log files.
