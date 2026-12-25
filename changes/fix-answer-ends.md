Fixed

- A Gemini Interactions answer ends as soon as the upstream says it is complete; clients no longer wait for the connection to close or time out.
- A Gemini Interactions failure, including an `error` event and a failed or cancelled completion, is reported as a failure; a numeric RPC code or `invalid_request` gives it its own status (rate limit, bad request and so on), no longer a server error. Tokens reported with the failure are still charged.
- When an answer fails after it has begun, a Claude Messages client gets the error type that matches the failure (rate limit, bad request and so on) instead of `api_error`.
- A Claude answer stopped by `model_context_window_exceeded` reaches other protocols' clients as cut off for length, not as a normal stop.
- A tool call from an OpenAI-compatible upstream keeps all its arguments when `finish_reason` arrives before the last part, or before the first. A call whose arguments are an empty string reaches a Claude Messages client as a call with an empty input, no longer as an error.
- xAI image requests with size `1920x1080` or `1080x1920` keep their shape and use 2k instead of 1:1 and 1k.
