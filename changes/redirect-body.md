Security

- A request to an upstream is no longer redirected to another address with its body. Before, a 307 or 308 could send the conversation to a host you did not configure when the request held no credential. It now fails with 502, as one with a credential did. A key in a header such as `X-ApiKey` counts as a credential.
