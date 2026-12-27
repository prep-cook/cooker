# Auth-file models and Vertex partner models

`../../fixtures/vertex_openapi_models_go.json` holds what CLIProxyAPI v8.0.35
(`ae3ee3be`, d9451cb6) does with auth files:

- `files`: each file goes through `synthesizer.SynthesizeAuthFile` with the fixture's
  `oauth-model-alias` config, then `registerModelsForAuth`. Each case records:
  - the `model_aliases` attribute, now also read from `models`, a list Go drops whole
    when an entry does not decode, with keys matched case-insensitively;
  - the `openapi_models` attribute;
  - the models the registry lists, sorted by ID;
  - the upstream model each request executes as (`ResolveExecutionModel`), and whether
    the registry lists it (`ClientSupportsModel`).
- `accounts`: `AuthKind` and `AccountInfo` for bare metadata, without an `auth_kind`
  attribute, holding a `service_account` or a `siwc` section.

The credential tests replay both sections.
