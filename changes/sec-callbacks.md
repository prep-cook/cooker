Security

- A sign-in callback whose `state` is absent or wrong now gets an error page, and the sign-in keeps waiting. Before, one such request from anyone who could reach the port ended the Claude, Codex, Sign in with ChatGPT, Antigravity or Devin sign-in.
- Every sign-in callback listener reads at most 16 KiB of request line and headers and answers a longer request with 431. The Devin listener had no limit.
- The Claude sign-in success page always links to `https://console.anthropic.com/` and no longer shows a setup notice. Before, a request could choose the link and show the notice.
- A Kimi, Meta or xAI sign-in fails when the server sends no verification URL, a URL that is not `https`, or a URL or user code with control characters. Nothing is printed or opened.
- An account email with `/` or `\` can no longer place an Antigravity credential file outside `auth-dir`.
- Answers of the Claude and Antigravity sign-ins and token refreshes, and of the Claude profile lookup, are read up to 16 MiB, and the Antigravity token exchange and account lookup time out after 30 seconds.
