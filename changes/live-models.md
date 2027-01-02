Fixed

- An OpenAI API key no longer lists `gpt-live` models. They take neither text requests nor the Realtime WebSocket, so a request to one always failed.
