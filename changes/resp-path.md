Internal

- A streamed Claude or Codex answer passes through the server with fewer JSON validations, copies, allocations and lock acquisitions per event, and an idle Claude stream no longer holds the buffer of a large event. The body bytes and the usage records are unchanged.
