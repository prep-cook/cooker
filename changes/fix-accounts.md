Fixed

- Importing a second Vertex service account of one project no longer overwrites the first. The document is named by the project and the account's address, and importing the same account again replaces only its own. The command-line import refuses a project or an address that holds a secret or a card number.
- A Claude login whose refresh token is expired or revoked, or whose account is on hold, is shown as needing attention and is no longer refreshed on a schedule. Sign in again, enable it again or refresh it by hand to try again.
- An Antigravity sign-in from the dashboard that finds no project now fails and saves nothing, as the command-line login does.
- The page after a sign-in no longer says that authentication succeeded before the result is known; it sends you to the dashboard. `GET /` names the server cooker.
