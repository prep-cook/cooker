Fixed

- Chat, Messages and Gemini requests reach a Codex or OpenAI Responses provider instead of being refused with 400: settings without a counterpart (`context_management`, `top_k`, stop sequences, seed, penalties) and hosted tools are left out, a thinking budget becomes the matching effort, a failed tool result goes on as text that starts with `Error: `, any Gemini function response object goes on as its JSON text, and thinking of another provider is left out of the history. Claude Code works with a Codex provider past its first tool call.
