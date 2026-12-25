Changed

- Errors from `/admin/v1` use one new format; scripts that read them need the change. Before: `{"error": "not_found", "resource": null, "pointer": null, "pointers": [], "message": "..."}`. After: `{"errors": [{"request_id": "...", "code": "not_found", "status": 404, "title": "...", "detail": "...", "links": []}]}`, with `resource`, `pointer` and `pointers` only where they apply.
- Every `/admin/v1` answer carries `X-Request-Id`, the id of the request in the access log. An unknown `/admin/v1` path or method now answers 404 with the code `unknown_route` instead of an empty 404. The terminal UI shows such an error as `HTTP <status>: <detail>`.
