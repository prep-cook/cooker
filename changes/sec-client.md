Security

- A `--management-base-url` without a scheme now means `https://` for any host other than `localhost` and loopback addresses, so the management key is no longer sent in cleartext by default. Write `http://` to keep plain HTTP.
- `config import` and online logins print control characters in a server's error text as spaces.
- `config import` refuses a server answer larger than 16 MiB.
- The private working database is now in `.cooker-work` beside `--db`, not in `/tmp/cooker`, so another local user can no longer stop the start by taking that name. To restore a backup after an unclean exit, remove the database's directory there.
