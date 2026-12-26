Fixed

- The image tool's tokens in a Responses, Chat, Claude or Gemini request that a Codex account answers count against the client key's limit, beside the model's, also when the response fails after it reported them. Usage records list the two apart. The usage the client reads is still the model's alone.
