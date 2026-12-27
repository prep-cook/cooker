Fixed

- Live and Realtime HTTP refusals now use an OpenAI error object. Read `error.message` instead of a string in `error`. Permission and rate-limit errors have distinct types.
- A call with a null session now returns a JSON error with status 400 instead of an empty 500.
- The media relay accepts the same proxy URLs as configuration validation, including spaces in passwords. It accepts final 2xx CONNECT replies and preserves early tunnel data.
- `live_session_end` warns when final counters cannot be stored. Use `cause` and `initiator` instead of `upstream_closed`.
- Internal: the relay shares address checks and reports malformed candidate IPs consistently. Removed tests for a nonexistent request log format.
