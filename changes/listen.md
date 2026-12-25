Security

- Without a client key and without a written `server.host`, cooker listens on `127.0.0.1` instead of every interface, and the start message says how to open it: add a client key or set `server.host`, then restart. A written host, `""` included, and a server with a client key listen as before.
- The Docker image keeps listening on every interface: it sets the new `CK_LISTEN_ALL=1`.
- A configuration write that changes the address the next start listens on, such as adding the first client key, reports `restart_required`. `config listener` prints that address, and LAN discovery does not advertise a server that listens on loopback only.
