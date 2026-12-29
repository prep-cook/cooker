Added

- Management API 0.18 can test a credential with one billable text request, even during cooldown. Tests use chat models only, retry once after a 401 if token refresh succeeds, and hide both old and new tokens in errors.
- Credential lists, details and test results show a Google verification link when Antigravity asks the operator to verify the account.
