Added

- Every `/admin/v0` answer names the API version in `Ck-API-Version`, now `0.2`. A request that names another version, or sends the header twice, is refused with 406 and `api.version_mismatch` before anything changes; a request without the header is served. The dashboard sends it and says when its version differs from the server's.
- `GET /admin` lists the API versions with their status (`v0`, `EXPERIMENTAL`, `0.2`), without a key. It answers 404 while the management API is off.
