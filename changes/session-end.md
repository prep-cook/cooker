Security

- Signing out of the dashboard (`DELETE /admin/v0/session`) refuses, with 403, a host name that is not listed in `management.allowed-hosts`, as signing in and the other management routes do.
