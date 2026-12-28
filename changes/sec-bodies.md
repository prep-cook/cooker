Security

- A multipart upload may have 100 header fields and 64 KiB of headers per part, and credential upload errors do not quote malformed headers.
- A request body that needs no management key has to arrive within 30 seconds.
- A credential document with a huge `expires_in` or expiry time no longer makes the credential list fail.
- The OAuth callback forwarder listens on loopback when the server does, and an accept error no longer stops it.
- A quota probe answer may hold 100,000 JSON values, and repeated keys no longer slow it down.
- Sign in with ChatGPT refuses tokens of another account than the credential names; a credential that names none takes the account of the tokens.
