Fixed

- Codex: with `upstream.codex.stream-bootstrap-buffering: true`, a streamed HTTP request whose account is rejected or disconnected after the opening events but before any content now moves to another account instead of ending in a broken stream. Usage the rejected attempt reported is still charged once.
