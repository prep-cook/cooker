Added

- The server can sign you in to the dashboard with a passkey in place of the management key. Set `management.passkey-origin` to the HTTPS address of the dashboard, such as `https://router.example`; empty, the default, leaves passkeys off, and an IP address cannot have them. The management key keeps working.
- Adding or deleting a passkey asks for the management key again. Deleting one signs out every dashboard session.
- The management API is version 0.11: `/admin/v0/passkeys` lists, adds and deletes passkeys, `/admin/v0/session/passkey` signs in with one, and `GET /admin` says in `passkeys` whether the address can use them. See `docs/GETTING-STARTED.md` for the set-up.
