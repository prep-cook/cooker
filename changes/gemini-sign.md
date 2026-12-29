Fixed

- Gemini server-tool signatures no longer attach to client function calls, and a tool-context refusal clears the affected replay entry.
- Google Vertex requests keep native thought signatures and replace or drop wrapped signatures that the endpoint rejects.
- Gemini Responses preserve thought signatures on the text and reasoning next to server tools, so the next request sends them on the right parts.
