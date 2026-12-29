Added

- Management API 0.18 shows a credential's prefix, excluded models, proxy setting and header names on read and edit. You can keep masked values without downloading the credential document.
- The credential model list now includes excluded models and marks each model with `excluded` and `testable`. It omits models unavailable on the account's plan.
- Credential and configuration reads show the proxy address and user name but hide the password. Enter the password again if you change the scheme, user name, host or port.
- The server rejects proxy URLs with a path beyond `/` to prevent password disclosure. Credential uploads reject masked proxy passwords.
- A failed proxy connection now names the proxy as the cause without revealing its credentials.
