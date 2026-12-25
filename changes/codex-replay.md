Fixed

- Codex CLI can go on after a tool call at every provider: a null `encrypted_content` in a replayed reasoning or compaction item means that there is none, where it was refused with status 400. A null `name` in a function call output no longer fails at a Responses provider.
- Gemini providers accept an assistant message between a tool call and its output, as Codex CLI replays it. The message goes into the model turn of the call, and an empty one is left out.
