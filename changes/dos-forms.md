Security

- Image, video and live-call forms are limited to 1000 parts. Each part of an image or video form is limited to 100 header fields and 64 KiB of headers. Image, video and live-call requests with a boundary longer than 70 characters are refused.
- `Content-Encoding` may name at most two codings, of a request and of an upstream answer.
- An image edit takes at most 1000 image references, and rewriting them or a video form's references no longer takes quadratic time.
- A data URI whose comma does not arrive within 1024 characters is refused instead of being read again with every piece of input.
- A request whose field pointers would take more than 16 MiB is refused.
- An unsupported Responses WebSocket message type is echoed only in part.
