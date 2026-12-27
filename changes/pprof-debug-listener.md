Changed

- In a build with the `pprof` feature, `observability.pprof.enable` opens the debug listener again. `observability.pprof.addr` must now be a numeric loopback address with a port, such as `127.0.0.1:8316` (the default) or `[::1]:8316`; any other address keeps it closed. Requests must use that address as their `Host`. `/debug/pprof/cmdline` returns 404. Disabling pprof or changing its address cancels requests in progress. CPU samples last at most 60 seconds, and the `pprof` build feature remains off in release builds, which warn that the setting has no effect.
