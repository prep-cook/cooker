Fixed

- Long Codex conversations on Claude models can be compacted: a `compaction_trigger` no longer gets a 400 with an Anthropic key or sign-in. Claude 4.5 and older, which Anthropic cannot compact, get a summary instead, also at `/v1/responses/compact`.
