Fixed

- Codex CLI's `namespace` tool groups and custom tools such as `apply_patch` now work with Gemini, Vertex and AI Studio credentials instead of being refused with 400. They are offered as functions, in later turns and in `tool_choice` too, and come back as the client's own calls. A conversation with a past web search can go on there too.
