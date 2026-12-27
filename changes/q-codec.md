Fixed

- Alpha Search forwards the client's request object and the upstream's answer object as they are. It no longer requires a `query` in the request or `results` in the answer.
- A request with tools, `tool_choice: "none"` and `parallel_tool_calls: false` is no longer refused by a Claude upstream.
- Interactions receives tool choices and structured output from Chat, Responses, Gemini and Claude clients. This includes Gemini requests that restrict calls to several named tools. Responses clients also keep their reasoning effort.
- Devin accepts `tool_choice: "none"` with an empty tool list. It refuses a forced tool choice or structured output, which it cannot enforce.
- Gemini clients: `presence_penalty`, `frequency_penalty`, `speech_config` and `image_config` are treated like their camel-case names, and `responseModalities: ["TEXT"]` is accepted on Chat upstreams.
- Chat clients that send `null` for an unset option are no longer refused by Gemini upstreams.
- A plain Chat response delta no longer stores a second, empty record.
- Internal: removed duplicated and unused codec code and corrected outdated comments.
