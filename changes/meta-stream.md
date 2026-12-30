Fixed

- Answers of Meta's API, and of any Responses provider that writes its timestamps as decimals, are no longer refused. Clients receive whole seconds.
- Meta requests omit replayed reasoning items that have no reference or content.
