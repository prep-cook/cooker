Internal

- `dashboard.lock` pins the dashboard package that releases will carry. `python3 -I tools/dashboard.py` downloads it, or takes a local copy with `--archive`, checks it and unpacks it into `dashboard/` for `CK_DASHBOARD_DIR`.
