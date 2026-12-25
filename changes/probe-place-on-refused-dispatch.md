Fixed

- A cooled account whose check request is stopped before it is sent, because the account changed in between, is checked by the next request at once, without the wait of about 30 seconds.
