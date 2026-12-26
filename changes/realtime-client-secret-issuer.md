Fixed

- A Realtime client secret now stops opening sessions once the `api-keys` entry that issued it is removed, or once keys are configured after it was issued under open access. It answers `invalid_realtime_client_secret` with 401. Sessions that are already open continue.
