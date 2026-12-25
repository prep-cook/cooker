Changed

- The dashboard's session moved to `/admin/v0/session`: `POST` signs in with the management key, `GET` checks the session and `DELETE` signs out. `/v8/management/session` answers 404. The cookie keeps its attributes. Errors take the `errors` array, with the new code `key_changed` (409) when the management key is replaced during a sign-in. After the update, sign in to the dashboard again.
