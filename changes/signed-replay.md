Fixed
- A Gemini thought that a Responses client replays with its signature goes back to Gemini with its text and signature. Before, both were left out.
- A signature that came without a text and signs no call goes back to Gemini as a part of its own. Before, it moved to the text or the call beside it, or was left out.
- An Interactions upstream gets the signatures of calls and thoughts back when a Responses client replays them, and the signatures of thoughts when a Gemini client does.
- A Responses client gets the signature of an Interactions tool call as a `reasoning` item before the call, or right behind it when the upstream sent the signature after the arguments. Before, it was a member of the call and was lost on replay.
- The `encrypted_content` of a `reasoning` item that signs a call starts with a mark that says so. Clients send it back unchanged.
- An unstreamed, signed Interactions thought keeps a text given as `summary`, and its signature when it has no text.
- A signature that an Interactions upstream repeats for one tool call is kept once. Before, the copies were joined into one invalid signature.
