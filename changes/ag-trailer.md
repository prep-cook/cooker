Fixed

- Ignore metadata-only stream events with an empty response object on Antigravity, Gemini API, and Vertex routes. Chat streams now finish normally instead of emitting an error and temporarily marking the model unavailable.
