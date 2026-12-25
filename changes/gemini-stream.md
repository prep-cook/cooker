Fixed

- A streamed answer from a Gemini provider reaches Claude Code and Responses clients as one text block instead of one block or message per chunk, and a thought arrives as one thinking block or reasoning item. Responses answers no longer carry an empty message with status `in_progress` for a thought, or an empty message for a tool call without a thought signature.
