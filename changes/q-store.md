Fixed

- A load balancer target with a model that its provider does not have is refused for the model, at the target; the answer no longer says that the provider is missing.
- Configuration writes point to the second use of a load balancer name, even when the write changes other settings.
- A Codex account whose Sign in with ChatGPT token is stored as `siwc.access` leaves its refusal behind when that token is replaced.
- Requests that list the available models, such as Antigravity web search and Codex sub-agents, read the model aliases once and no longer once for every model and account.
- Internal: cooldown saving is a switch and no longer a directory, the token comparison and the login fence each exist once, the storage layer no longer uses the management API, and unused credential store methods are gone.
