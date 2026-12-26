Fixed

- A whole answer from an OpenAI-compatible upstream with more than 1,024 bytes of text, reasoning or refusal reaches every client as text. A Responses client's answer broke off after its first events, a Claude client's answer lost the text, and a Gemini client got it as a file.
- A Gemini client gets a refusal as text, whatever its length and whether or not the answer is streamed. A short or streamed refusal was left out.
