Security

- A video download no longer reaches a private network when the xAI upstream is public. Before, the address in a finished job, or a redirect from it, could point cooker at a host in your own network. The request now fails with 502. An upstream whose `base-url` is itself on a private network is not checked, and through a proxy only an address written as an IP address or as `localhost` is.
