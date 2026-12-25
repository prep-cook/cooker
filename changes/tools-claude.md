Fixed

- Codex CLI can use namespaced and freeform tools with Claude. Calls keep their original names, IDs and text input in both streamed and buffered responses.
- Claude receives tools declared in `additional_tools` anywhere in the conversation. If filtering removes every tool, cooker omits `tool_choice` and still rejects a forced choice.
