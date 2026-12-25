Changed

- A source build no longer fails when the dashboard has not been built. `/management.html` then says that the build has no dashboard and how to build one. Docker images always contain the dashboard.
- `CK_DASHBOARD_DIR` names the directory of a built dashboard to embed (default `dashboard`), and `CK_DASHBOARD_REQUIRED=1` fails the build when there is none.
