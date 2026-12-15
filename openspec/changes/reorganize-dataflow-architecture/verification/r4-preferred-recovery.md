# R4: A recovered preferred target does not take back a session

The fixed Rust baseline and the tested candidate both keep a session on its fallback target after the preferred target becomes available. A new session succeeds on the preferred target before the probe sends the existing session again.

This comparison used the executable pins in [R4 round-robin routing](r4-round-robin.md), with fresh private state for each CLI. Both normal CLI processes used fill-first routing, target order A then B, session affinity, and two loopback Chat-compatible targets. The probe checked the actual mock recipient, mapped upstream model and complete client SSE response without using application logs to infer selection.

| Request | Actual upstream trace on each version |
| --- | --- |
| Fresh control before failure | A returns `200`. |
| New session during a controlled rejection | A returns `429` once and B returns `200`. |
| Fresh control after cooldown | A returns `200`. |
| Reuse the session bound to B | B returns `200`; A receives no request. |

Both CLIs returned four complete HTTP `200` streams, made five actual upstream requests and exited 0 after `SIGTERM`. The mock's single `429` included `Retry-After: 1`. The first probe checked recovery after 1.6 seconds and stopped on the baseline: the fresh control still reached B. Both schedulers impose a 10-second floor on a hinted `429` (`scheduler.rs` in `546ca49d`; `crates/ck-quota/src/upstream/state.rs` in the candidate). The successful run waited 10.6 seconds in fresh state. The fresh control hitting A, not the elapsed time alone, establishes that A was selectable before the existing session stayed on B.

This checks one routing workflow, not all scheduler policies, session expiry, durable accounting or final-tree acceptance. The initial incomplete run and successful raw receipts are retained separately; no live upstream was contacted.
