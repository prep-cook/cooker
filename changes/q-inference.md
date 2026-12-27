Changed

- A model that no provider serves is answered with 404 instead of 400, and Anthropic clients see `not_found_error`. A request that names no model or sends a blank name is still a 400.
- An image-only model on a text route is answered with 400 instead of 503, so SDKs stop retrying it.
- `GET /v1/responses/{id}` refuses `stream=true` and `starting_after` with a 400 instead of answering JSON that reads as an empty event stream.
- The Anthropic model list shows the token limits set by `metadata`.
- `GET /v1beta/models/{model}` returns the same object as the list, including `supportedGenerationMethods`, and a miss is a Google-style 404.
- `GET /v1beta/models` and its lookup include the configured model routers. Standard catalogs show the router instead of a registered model of the same name.
- An Anthropic client looking up a missing model gets Anthropic's `not_found_error`.
- A Responses WebSocket error caused by a cooldown or unavailable accounts carries `headers.Retry-After`.
- A background response refused for lack of stream storage no longer blames `previous_response_id`.
- Internal: the image model lists are one table each, and unused code was removed (the converters for Interactions clients, the unmounted keep-alive endpoint, the decoder that re-read the model list for lookups).
