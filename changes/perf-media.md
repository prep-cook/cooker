Changed

- Long text in a request is kept as text until it is sent upstream instead of being coded as base64 and decoded again, which removes most of the passes over it. The bytes sent upstream are the same.
- A further attempt of an Anthropic request that carries a long plain-text document rebuilds the request instead of failing.
