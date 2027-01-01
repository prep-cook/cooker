Changed

- Claude, OpenAI and Gemini API keys on official endpoints list and route only models their own keys can use once model discovery succeeds.
- Ignore malformed model entries, keep new Gemini models limited to chat and image generation, and warn once per credential when model discovery fails until it succeeds again.
