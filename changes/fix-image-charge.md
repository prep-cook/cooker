Fixed

- An image that a Codex account draws for an Images request counts the tool's tokens against the client key's limit, beside the model's. Usage records still list the two apart.
- A Codex image that fails or ends incomplete after its usage was reported is charged for that usage and has its usage records. The client gets the same error as before.
