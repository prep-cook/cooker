Fixed

- A Codex CLI, Claude Code or Chat request now reaches a Gemini provider instead of being refused: several system and developer messages are accepted, hints and hosted tools Gemini does not have are left out, reasoning of another provider is not replayed, and tool schemas, failed and non-text tool results are sent in the form Gemini takes.
