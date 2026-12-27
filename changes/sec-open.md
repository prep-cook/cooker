Security

- When the last client key is removed while the server runs and `server.host` is not written, the client routes refuse other computers with 401 until a key is added, also on a WebSocket that is already open. Before, the server served everyone who could reach it until a restart. A written `server.host` and the Docker image (`CK_LISTEN_ALL=1`) keep accepting them.
- An HTTP/2 connection is closed when its preface does not arrive within 10 seconds of connecting, or when it has had no stream for 120 seconds. A stream that waits is not cut.
- Removing an upstream login closes the upstream WebSockets it serves, including one whose handshake is still running, and a turn running there ends. Before, a socket stayed open and could serve a new login stored under the same name.
