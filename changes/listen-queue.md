Fixed

- With `server.host` set, up to 1,024 new connections wait to be accepted, as without it. The queue held 128, and a client past it waited a second.
