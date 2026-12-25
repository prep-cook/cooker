Changed

- The configuration routes moved from `/admin/v1` to `/admin/v0/config`, without an alias: `r/{kind}[/{id}]` is `config/resources/{kind}[/{id}]`, `apply` is `config/apply`, `effective/config` is `config/effective`, `revisions` is `config/revisions`, `export` and `import` are `config/export` and `config/import`.
- `/admin/v1/credentials` is `/admin/v0/credential-sources` and `/admin/v1/credentials/batch` is `/admin/v0/credential-sources/batch`. The document bytes are answered only with `?include_secrets=true`.
- Every configuration write names what it replaces: a resource write its own revision in `If-Match`, or `If-None-Match: *` for a new one; apply, import and restore the global revision. Without it the answer is `428`, with a stale one `412`.
- Every item of a credential batch names the hash of its current document in `if_match`, or `if_none_match: true` for a new one. A batch with an item that has neither is refused with `428` and writes nothing.
- Lists answer `{"<name>": [...], "links": [...]}` and take `limit` (at least 1) and `marker`: `items` is now `resources`, `documents` is now `credential_sources`, and `before` of the revision list is now `marker`. An unknown query parameter is refused with `400`. One revision is answered as one object with its `changes`.
