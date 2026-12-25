Fixed

- A response that never ends no longer keeps cooker from stopping. After the stop signal, responses in progress have 30 seconds to finish; then they are cut, and the usage the upstream reported so far is charged and saved. A sign-in whose provider never answers no longer keeps it from stopping either; one that has not started to save by then saves nothing and has to be repeated. Set the stop timeout of a container to 40 seconds or more (`docker stop -t 40`, `stop_grace_period: 40s`), because Docker kills it after 10 seconds by default.
