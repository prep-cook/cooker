Fixed
- A Responses client no longer gets a message item with an empty text part beside a Gemini or Interactions tool call. A thought signature with no text to travel on arrives as a `reasoning` item with `encrypted_content` and an empty summary, before the call it signs.
- A Gemini thought signature that a Responses client replays in its input is sent back to Gemini on the call or text it signed.
- A request translated to Gemini puts the signature placeholder only on a model turn's first tool call, and only when that call has no signature. Parallel calls behind it go without one.
