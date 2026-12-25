Changed

- The management API refuses a secret or a card number in a plain text field with 400: a message, a description, an id, a name or alias, or the file name or `note` of a credential. The error names the field and does not repeat the text. Text that is already stored is kept. The formats and fields are in `docs/CONFIGURATION.md`, "Text that is refused".
- `cooker config import`, `config validate` and the first import of `config.yaml` apply the same check.
- The access log masks a secret or a card number in a request path. Errors about `codex.live-media-relay.public-ip`, ICE server URL schemes, `server.trusted-proxies` entries and `metadata` chains name the field and no longer print the value.
