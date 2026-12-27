Changed

- A configuration takes text settings only as text: an unquoted number or boolean, such as `api-key: 12345`, is refused with the name of the setting. Put it in quotes.
- Switches take only `true` or `false`, `disable-image-generation` also `chat` or `passthrough`, and whole-number settings no longer take a fraction. `yes`, `on` and `off` are refused.
- The config reader rejects YAML tags such as `!!binary` and reports the line when an anchor name is redefined.
- In untyped payload rule values, YAML reads `1_000`, numbers with leading zeros such as `0100`, and unquoted dates such as `2001-1-2` as text. Write `1000` for a number.
- `cooker discover` stops with an error when an interface name in the configuration is not text, instead of scanning with a changed filter.
- Errors of the management API about a setting no longer begin with `parse config payload:` and name the setting they are about.
- The refusal of an unknown `metadata` override says that `max_input_tokens` sets only Gemini's `inputTokenLimit` and that `context_window` is for other models.
- Requests with an API key no longer copy the whole configuration when a setting under `oauth.providers` is written.
- Internal: one YAML reader, one routing view and shared readers for the proxy, log and commercial-mode settings replace the copies.
