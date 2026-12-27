Security

- A request can no longer hold the proxy for minutes with a very large history, tool list, tool schema or content type list: request shaping now does each of these in one pass.
- Finding the session of a request no longer rescans a large body for every field it looks for.
- A request that the `requests.payload` `default` and `default-raw` rules would grow by more than 64 MiB is refused with 400.
- `disable-image-generation` also removes the image generation tool from `additional_tools` input items.
