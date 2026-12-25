Changed

- Opt-in observations for Anthropic token counting now distinguish a selected neutral upstream rejection from local refusal. Count rejection records use `obs1.v2`; existing routes keep their `obs1.v1` format. Rolling back the binary requires a compatible observation snapshot, not a configuration or quota restore.
