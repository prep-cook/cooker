Fixed

- Antigravity preserves all Chat text and reasoning in each chunk and counts tool prompts as uncached input.
- Antigravity rejects unfinished buffered answers and still counts the tokens the upstream reported.
- Antigravity charges reported usage even when a buffered upstream connection breaks.
- Antigravity reports an upstream error inside a buffered answer with its own status.
- Antigravity reports blocked prompts as filtered in Chat and Responses. Messages reports blocked prompts and filtered answers as refusals.
- Antigravity forwards Messages JSON schemas, supports Gemini JSON streaming, and counts prompts in wrapped Gemini requests.
- Gemini and Vertex discard an outdated token total when a later event reports a count without a total, and count thoughts reported without an answer.
