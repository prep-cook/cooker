Fixed

- A Realtime client secret now stops opening sessions once the `api-keys` entry that issued it is removed, or once keys are configured after it was issued under open access. It answers the same `invalid_realtime_client_secret` 401 as a secret from a removed control key. Sessions that are already open continue.
