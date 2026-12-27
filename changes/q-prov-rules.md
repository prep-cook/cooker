Fixed

- Vertex service-account requests to the OpenAI endpoint use `cooker` as the User-Agent unless the credential supplies one.
- Both payload rule protocol selectors accept the same Responses names. Configuration rejects unsupported rule paths and invalid raw JSON strings and reports their locations.
- Devin static lookup uses the embedded model catalog, and effort aggregation retains thinking metadata.
- Local model entries read only the documented kebab-case fields.
- Reuse request buffers, snapshot settings, JSON editors and catalog definitions, and simplify executor dispatch.
