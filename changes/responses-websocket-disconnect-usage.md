Fixed

- A Responses WebSocket turn whose client disconnects early is now charged for the usage the upstream reports within 30 seconds of the disconnect. The gateway keeps the upstream connection and the turn's concurrency slot until the response ends or that time passes, then closes the connection.
- When a client disconnect makes the gateway interrupt a Responses turn, the usage that the upstream reported is charged even if the interrupt left an item unfinished.
