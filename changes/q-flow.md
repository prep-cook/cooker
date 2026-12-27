Changed

- `streamGenerateContent` without `alt=sse` answers with a streamed JSON array, as the Gemini API does; `alt=sse` still selects events.
- OpenAI videos are created at `POST /v1/videos` and downloaded at `/v1/videos/{id}/content`; xAI's create is `POST /v1/videos/generations`. `GET /v1/videos/{id}` answers in the form of the API that created the job. A refused OpenAI submission returns an error without a job ID. The `/openai/v1/videos` routes are gone.
- A method that a path does not take is refused with `405` and `Allow` instead of an empty `404`. An unknown path of a client API and an image route that is turned off answer `404` with an error that says why. `HEAD` works on `/`, `/healthz` and the model lists.
- Buffered answers over 2 KB carry `Content-Length`.
- Quota and busy refusals have the error form of the Anthropic and Gemini APIs on their routes. OpenAI quota and busy refusals include `param` and `code`. The reason a stream cannot be resumed is in `code`.
- Anthropic answers carry one `request-id` from cooker, even with upstream header passthrough. Model lookup errors follow the same API choice as successful listings.
- A WebSocket `response.append` is refused; it used to run without the previous turn.
- The client keys `your-api-key-1`, `-2` and `-3` are refused in the configuration, and the page that replaced the server while one was set is gone. A server whose stored configuration has one does not start until it is replaced.
- The quota probe and the credential edit refuse text after their JSON object, and a body over the limit whatever it holds.
- `/devin/callback` is gone; Devin returns to `/callback`.
- Response parts that the client's protocol cannot carry are named once in the debug log.
- Internal: stream failures are told apart by cause instead of by message, unread results no longer pass through every attempt, and `Duration` text, JSON scanning and `oauth.model-alias` are each read in one place.
