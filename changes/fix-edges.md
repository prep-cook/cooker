Fixed

- An HTTP/1.1 connection that does not deliver a whole request head within 120 seconds is closed. A client that sends its next request slowly on a kept connection meets the same limit.
- Configuration writes report `restart_required` for changes to `realtime.*` and `server.commercial-mode`, and when an example API key is added to a server that started without one.
- `config import --management-base-url` says when the server needs a restart.
- `config backup` no longer leaves an incomplete file under the destination name when it is cut short.
- An unknown Gemini action answers 404 instead of an empty 200.
- The Gemini model list names `generateContent` for Imagen models instead of `predict`.
