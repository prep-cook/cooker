Fixed

- Update checks report the most recently published release, including pre-releases.
- Enabling file logging keeps the startup log directory, and declared oversized requests leave error logs.
- `RUST_LOG` in `.env` now controls logging when it is not set in the environment.
- The stream pool's startup error names the kernel feature it requires when that feature is unavailable.
