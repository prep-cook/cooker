Fixed

- A configuration that does not name `server.port` listens on 8317, as documented, instead of a random port. A written `port: 0` still lets the system choose one.
