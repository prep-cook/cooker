Fixed

- Claude now receives web search requests from Responses, Chat Completions and Gemini clients and returns search citations in the client’s format.
- Compatible endpoints must opt in to hosted web search. Null domain filters leave the search unrestricted. The proxy rejects invalid filters and conflicting tool names.
- Responses streams the search action from the first event, marks interrupted searches as failed and sends citations in index order.
- Chat Completions links web citations to the cited text with character offsets.
- Gemini links sources to the cited text even when the answer spans several stream chunks.
