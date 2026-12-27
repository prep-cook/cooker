# Vertex API-key config models

`../../fixtures/vertex_models_go.json` holds the models CLIProxyAPI v8.0.35
(`ae3ee3be`) registers for a Vertex API-key entry: `config.ParseConfigBytes` (whose
`SanitizeVertexCompatKeys` keeps a model with a name and no alias since d9451cb6),
then `buildVertexCompatConfigModels`. Its `execution` section holds the upstream
model each request model executes as, for credentials synthesized from a second
config: `executionModelCandidatesWithAlias`. The credential tests replay both.
