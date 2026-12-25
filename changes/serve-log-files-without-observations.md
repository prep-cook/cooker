Fixed

- `/v0/management/request-log-by-id/{id}` serves a log file on disk again when the observation store cannot open. Without a file it still answers 500.
