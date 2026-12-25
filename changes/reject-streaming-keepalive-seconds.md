Removed

- The settings `requests.streaming.keepalive-seconds` and `requests.streaming.send-keepalive-before-ft`, which had no effect, are gone, and with them the whole `requests.streaming` group. The gateway does not start with a configuration that still has the group, even an empty one. Before upgrading, delete it from the stored configuration through the dashboard or the management API: once the database exists, editing `config.yaml` does not change it. For a first import, delete it from the YAML file.
