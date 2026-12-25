Changed

- The dashboard is developed in its own repository, `prep-cook/gnocchi`. cooker still ships as one image with the dashboard built in: `dashboard.lock` pins its version and checksum.
- A source build needs no Node. `python3 -I tools/dashboard.py` downloads the pinned dashboard, checks it and unpacks it into `dashboard/`; `--archive` takes a local copy instead.
- With `CK_DASHBOARD_REQUIRED=1`, a `dashboard/` of another version than `dashboard.lock` names stops the build.
