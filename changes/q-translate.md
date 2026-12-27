Fixed

- Messages replies now include zero token counts when the upstream reports no usage. If it reports only input tokens, replies show `output_tokens: 0`. This does not change quota charges.
- Chat stream errors now use `message`, `type`, `param` and `code` instead of a numeric `status`. Gemini stream errors report the failure status and distinguish cancellation from upstream failure.
- Gemini requests can specify `text/plain` without a schema when routed to Chat, GLM or Messages.
- Responses continuations accept long text in either turn. Live and retrieved responses show the local `previous_response_id` and echo supplied output limits, reasoning and text options when the upstream omits them.
- Responses honors `text.format` even when the request also contains `response_format`. Data URLs with MIME parameters work whether they arrive whole or in pieces.
- Request codecs share field and provenance writers, scan retained input once per batch and reuse ordered multipart image edits. Translation tests now check expected results instead of accepting known mismatches.
