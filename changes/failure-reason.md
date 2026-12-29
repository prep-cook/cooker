Fixed

- Clients get the upstream's reason when it rejects a request after starting the answer, including on Antigravity streams. Account and service errors stay generic after the answer starts.
- Failed attempt logs show the upstream error code and type, not its message.
