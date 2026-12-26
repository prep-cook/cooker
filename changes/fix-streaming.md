Fixed

- On the Responses WebSocket, a warm-up (`response.create` with `"generate": false`) no longer becomes a paid answer when its account has no upstream WebSocket. cooker returns an empty completed response, which the next turn can name as `previous_response_id`. A plain HTTP request with `"generate": false` gets 400.
- `response.interrupt` with the ID of the running response stops that response: the client gets `response.incomplete`, the usage is charged and the socket stays open. It was always refused before.
- A streamed background response can be read with `GET /v1/responses/{id}`, cancelled and deleted while it runs. These calls answered 404 before.
- A cancelled background response is charged the usage its upstream had reported. Some upstreams' usage was recorded as zero before.
