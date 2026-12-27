Fixed

- Explicit session IDs no longer share a derived upstream conversation key.
- Anthropic requests that turn thinking off with `between_tools` are sent with thinking off to compatible upstreams unless the request also gives an effort.
- Strict configuration validation rejects the removed `interactions` setting on Vertex API keys.
- Deferred image and video polls use the model routed at creation, even when the client supplied an alias.
- xAI WebSocket requests configured for the chat proxy connect to the official API instead. Other WebSocket requests still use their custom relay URLs.
- Malformed xAI OAuth replies identify the failing phase without including response values.
- Simplified session, replay, thinking, and endpoint handling and removed obsolete fixture generators.
