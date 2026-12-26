Fixed

- A whole answer (not streamed) no longer fails because the upstream sent it in many small pieces. A Chat Completions client's answer failed after 1,388 pieces of text or reasoning, and a Claude client's after about 15,000. Gemini and Responses clients had a limit of the same kind. What a client's answer takes in cooker now follows its length, for text, reasoning, refusals, signatures and tool arguments, also when a Responses upstream numbers its events or a Chat upstream reports usage with every chunk.
- The same limit is gone for a streamed answer to a Responses client, whose last event repeats the whole answer, for the tool arguments of a streamed answer to a Gemini or Claude client, and for the text and tool arguments of any streamed answer from a Responses upstream.
- A Gemini client's tool call whose only piece of arguments is empty now has no `args`. The answer failed before.
