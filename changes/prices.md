Added

- Refresh token prices without a server release, override rates globally or by API key group, and inspect effective rates at `/admin/v0/model-prices`. The endpoint distinguishes rates named in the list from effective rates that use fallbacks.
- Price override patterns ignore case and `*` matches across `/`. Each list rejects duplicate patterns, ignoring case.
- Ignore reseller entries without a canonical ID when looking up maker prices by model name. Apply only context tiers to long inputs. In-flight requests keep their API key group's prices if the group changes.
