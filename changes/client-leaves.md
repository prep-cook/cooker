Changed

- When a client disconnects, cooker now stops the upstream request at once, before or during the answer. For a key with a quota (`access.control-keys`) it first reads the upstream on for at most 30 seconds, so that usage reported at the end is still charged; then it closes the request and charges the usage reported so far. The usage record shows the attempt as cancelled (status 499), and the account gets no failure or cooldown. Before, the upstream ran on to the end and was charged in full.
- A request that should run to the end without its client must say so when it starts: `"background": true` on a Responses request, or the header `X-Ck-Stream-Cursor: v1.e.0` on any request whose stream you want to resume.
