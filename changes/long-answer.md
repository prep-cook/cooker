Fixed

- Long Codex conversations now finish even when the final event contains a large usage breakdown. Responses clients receive the breakdown, and the reported tokens count toward costs and key limits. The usage of an answer with very long `logprobs` is no longer lost either.
