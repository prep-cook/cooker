Fixed

- Claude Messages clients get the whole answer from a Gemini account that returns safety ratings or citations; the request failed, buffered or streamed. The ratings and citations are left out, since Messages has no form for them.
