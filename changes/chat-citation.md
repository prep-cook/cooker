Fixed

- Chat Completions clients get the whole answer when a Codex account cites a web page; the request ended in a 500 `stream.producer_lost`, or in a closed connection when streaming. The citation arrives as a `url_citation` in `message.annotations`, or `delta.annotations` when streaming, with indexes that count within the whole message. Web citations from Claude and Gemini accounts arrive the same way without indexes, and file citations and other annotations that Chat Completions has no form for are left out of the answer.
