Fixed

- A Kimi Chat Completions event, or a non-streamed answer, larger than 1 MiB no longer fails the request. One tool argument over 1 MiB that comes in a single event still does.
- An upstream `event: error` with no data now fails a Chat stream instead of ending it as a success.
- Reasoning token counts that a Chat upstream (such as SGLang) reports directly under `usage` now appear in the usage record.
