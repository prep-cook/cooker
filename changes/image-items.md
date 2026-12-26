Fixed

- An image that a Codex model draws beside its text reaches Chat Completions and Gemini clients; the request failed before. A Chat client gets it in `message.images`, or in `delta.images` when streaming, as an `image_url` part with a `data:` URL and its `index`. A Gemini client gets an `inlineData` part. Previews of an image that is still being drawn are left out. Claude clients still get the text without the image, because a Claude answer has no block for one.
