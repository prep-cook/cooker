Added

- `GET /admin/v0/usage/costs` shows the tokens of all requests per day, client key, provider or model, and what the same tokens cost at the model maker's list price. The amount is not a bill. The server keeps 90 days, also for client keys without a limit. The price list comes with the server; tokens of a model without a price are shown as `unpriced_tokens`.
- The management API is version 0.13 and the database schema is 7.
