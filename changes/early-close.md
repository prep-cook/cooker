Fixed

- When the server refuses a request without reading its full body, the HTTP/1 response tells the client to close the connection.
- Stream errors now say when the upstream timed out instead of reporting invalid input or a generic failure.
