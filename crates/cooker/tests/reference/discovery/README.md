# Discovery goldens

The `../../fixtures/discovery_*.json` files hold outputs of CLIProxyAPI at `6fecc6e`,
produced by running the real Go code:

- `discovery_go.json`: `internal/discovery` helpers (TXT records, instance names,
  subtypes, service types, interface rules, browse entry conversion and merging,
  `BuildServiceSpec` errors).
- `discovery_cmd_go.json`: the exact stdout, stderr and exit code of
  `runDiscoverWithOptions` for fixed browse results, terminal sanitizing and the
  config interface filters.
- `discovery_main_go.json`: `argvEnablesBoolFlag`, `resolveManagementBaseURL`,
  `modelCatalogUpdaterPlan` and `godotenv.Unmarshal` cases.

The last eight `config_filters` cases (`!!binary` interface names through aliases,
merge keys, invalid base64 on and off the path, a quoted merge key, an aliased sequence
as a merge operand) were recorded against v8.0.35 (`ae3ee3be`) with Go 1.26.4; `LoadDiscoveryScanFilters` is
unchanged between the two.

`../../fixtures/discovery_go_packets.json` holds probe, announcement, answer and goodbye packets from the reference mDNS advertiser. The capture used an isolated Linux dummy interface.
