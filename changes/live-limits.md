Fixed

- With a Claude or Gemini API key, the model lists give the context window and output limit that the provider reports for your key. Built-in numbers hid them: `claude-sonnet-4-6` was listed with 200,000 input tokens instead of 1,000,000.
