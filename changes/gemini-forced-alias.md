Fixed

- Gemini Generate requests through a forced alias now use the requested action's buffered or streaming mode when neither `alt` nor `$alt` is present. Explicit query keys keep their existing behavior.
