Fixed

- Antigravity: counting the tokens of a conversation fragment, such as a tool result without the call before it, no longer fails with 400, and a Gemini client's count includes such a result instead of dropping it.
- Antigravity: compacting a conversation no longer forces the summary into the JSON format asked for your answers.
- Antigravity: a tool parameter named `enum`, `const` or `additionalProperties` is no longer removed or rewritten.
- Antigravity: a tool schema that writes its type as `OBJECT` now gets the same placeholder fields as one that writes `object`.
