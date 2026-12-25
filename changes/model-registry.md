Fixed

- A Chat, Responses or Gemini request without a token limit works with Claude accounts again: it gets the model's own output limit instead of 400 `max_tokens is required`.
- Limits, thinking levels and web search support follow the accounts that offer a model, and change with them without a restart. Antigravity models with web search run a lone web search tool as a native search.
