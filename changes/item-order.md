Fixed

- Responses streams close each Claude message before the next tool call or reasoning item. Text after a call starts a new message, in the same order as in buffered answers.
- Gemini replies translated from Chat put reasoning before the answer in buffered responses and keep streamed reasoning in arrival order.
