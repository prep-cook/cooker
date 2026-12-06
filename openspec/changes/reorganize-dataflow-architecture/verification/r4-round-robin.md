# R4: Sticky routing with two loopback targets

The fixed Rust baseline and the tested candidate both keep one session on the same target and spread independent sessions across both targets under round-robin routing with session affinity enabled.

| Input | SHA-256 of the tested executable |
| --- | --- |
| Rust baseline `546ca49dec5697ec84f8fb75015c2fafbc4574fc`, release profile | `5fd385ea0f0efe43d4ccd8510f9d06d0c48fac5f3fd91d5c9d2f98c10d9efcca` |
| Candidate source tree `2d46efd46da619ca0c3866410274e89e24c81c0f`, development profile | `f2ec29850d6df5001af9c19ee7fd04832e741d0b6a84849c4c2dee5decac1b88` |

Each CLI started through its normal configuration entry point with synthetic credentials and two loopback Chat-compatible targets. Both listed the shared public alias through an authenticated `GET /v1/models`. The probe sent ten Chat stream requests with one `X-Session-ID`, followed by ten requests with distinct session IDs. It checked the actual mock recipient and mapped upstream model for every request, independently of logs.

| Run | Repeated session | Independent sessions | Delivery and shutdown |
| --- | --- | --- | --- |
| Baseline | All ten reached A | Five reached A and five reached B | 20 complete HTTP 200 streams, one upstream hit each; SIGTERM exit 0 |
| Candidate | All ten reached A | Five reached A and five reached B | 20 complete HTTP 200 streams, one upstream hit each; SIGTERM exit 0 |

Both runs used read-only executables, loopback-only networking and separate private ZFS state. The paired command exited 0. No request reached a live upstream.

This check does not establish that a recovered preferred target cannot take an existing session back. It does not measure resource use, verify durable billing, diagnose historical attempt-log truncation, or satisfy final-tree R4 acceptance. Raw execution records remain separate from this source branch.
