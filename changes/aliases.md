Changed

- `routing.strategy` takes only `random`, `round-robin`, `fill-first`, `weighted-round-robin` or `soonest-reset`. Another word, such as `wrr`, `ff` or `reset-first`, is refused; an unknown one was read as `round-robin` before.
- `upstream.codex.stream-bootstrap-timeout` takes a duration, a number of seconds or `off`. Anything else, including `none`, `unlimited`, `disabled` and `never`, is refused when the configuration is read; it used to turn the timeout off with a warning at most.
- A Kimi sign-in takes `domain` `kimi.com` or `kimi.ai` only; account files may still write the site in other words.
- Sign-in callbacks and the model definitions channel no longer take second provider names, such as `grok`, `x-ai`, `muse`, `openai` or, for Claude, `anthropic`.
- `oauth.providers.codex.live-media-relay.allow-private-remote-ips` is gone; use `disable-private-remote-ips`.
- A `config import` that a running service refuses prints the reason and the setting, not the status alone.
