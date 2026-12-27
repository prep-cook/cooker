Security

- The RESP protocol on the main listener takes at most 16 arguments of 4096 bytes each per command, before and after `AUTH`. A larger command is answered `ERR protocol error` and the connection closes.
- A RESP connection that has not signed in within 10 seconds is closed. A signed-in one may stay idle.
- A change of `management.secret-key` or `management.allow-remote` closes every signed-in RESP connection, subscribers included.
