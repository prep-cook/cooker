Fixed

- Codex: the output token limit you ask for (`max_output_tokens`, `max_tokens`, `max_completion_tokens`) now reaches the upstream. A limit from 1 to 15 is raised to 16, the smallest the Codex backend accepts. Sign in with ChatGPT credentials still send no limit.
- Codex: `web_search_call.results` in `include` is no longer dropped.
- Codex: inline audio now works on the ChatGPT backend, which takes it as a data URL.
- Codex: a tool whose schema uses `uniqueItems` no longer fails; the keyword is removed before upload.
