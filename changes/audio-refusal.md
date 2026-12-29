Fixed

- Inline audio works with an OpenAI API key on the official hosts, including the regional ones. It is sent in the form they accept.
- When Claude refuses a request and says why, Responses clients now receive the category and the explanation in `response.error`.
