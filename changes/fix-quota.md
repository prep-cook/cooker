Fixed

- A rate-limited Antigravity or Gemini answer now keeps the reset time it states: the `Retry-After` header, the snake_case retry fields and messages such as "Resets in 1h19m6s" are read, and the longest believable delay applies.
- A Devin sign-in shows the daily and weekly quota at once, without waiting for a refresh.
- Raising the usage queue retention no longer brings back records that had already expired.
- The Devin catalog now lists GPT-6.3 Astra, Ergo 1.0 and SWE-2.1 Priority.
