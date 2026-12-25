Fixed

- Responses clients no longer get a `message` item with no text beside a tool call, for example from a Claude account that answers with only the call, or a Chat upstream that sends `"content": ""`. An answer with neither text nor a call now has no `message` item either.
