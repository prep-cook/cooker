Changed
- Send `X-Ck-Stream-Cursor` on the original request to make its answer resumable. Background Responses requests remain resumable without the header.
