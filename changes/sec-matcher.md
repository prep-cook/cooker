Security

- One client key can no longer stall routing for everyone with stored conversations that all resemble one request. Recognising a compacted conversation now does a bounded amount of work, however many conversations are stored.
- A session ID that a client sends counts only for its own client key. Before, two client keys that sent the same session ID shared one account binding, so one could move the other's conversation to another account.
