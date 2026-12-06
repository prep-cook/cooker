# Release preflight: streamed Claude Messages

This diagnostic run compared `546ca49dec5697ec84f8fb75015c2fafbc4574fc` to `200d3c98d60d85871526901ab9858b2a71544f7c` (v4 assembly before Responses WebSocket). It does not qualify either for release. The full performance matrix and all latest features must be measured on the finished version.

Both used `cargo +1.99.1 build --release --locked --offline -p cooker`, with the default feature set on both trees and the same copied UI. The earlier 49,570,200-byte baseline with `ck-server/media-relay` is a different input and is not used for this comparison. The two diagnostic release binaries were 44,596,120 and 34,648,600 bytes; incomplete feature surface makes that difference unsuitable as a release-size claim. Build logs, input hashes and binaries are in `/var/tmp/cnx-perf-preflight`.

`timeout 565 bash /var/tmp/cnx-perf-preflight/run-pairs.sh` reused the baseline `bench/messages/main.go` unchanged. Its copied launcher uses the shared `/healthz`, `--local-model` on the baseline to disable catalog fetch, and loopback-only `/var/tmp/netless`. CPU pinning: server 0–3, mock and load generator 4–7. Each run had 160 requests, four streams, payloads 100–500 KB, and 30 s settle time. Two warm-ups excluded; alternating order across three valid pairs; all eight runs completed with zero request failures. Host one-minute load ranged 1.2–2.8 on 20 logical CPUs. This is a recorded diagnostic load window, not an independently confirmed idle-host final gate.

Raw evidence: `/var/tmp/cnx-perf-preflight/run.eZbTjC/{results.jsonl,host.txt,load.txt,*.rss.tsv}`. Medians of the three per-run values:

| Metric | Baseline | Diagnostic v4 | Change |
| --- | ---: | ---: | ---: |
| Idle RSS (KiB) | 21,016 | 22,636 | +7.7% |
| Peak RSS (KiB) | 159,200 | 164,812 | +3.5% |
| Settled RSS (KiB) | 150,964 | 162,704 | +7.8% |
| Process CPU (s) | 3.30 | 4.06 | +23.0% |
| TTFB p50 (ms) | 15.935 | 18.517 | +16.2% |
| TTFB p99 (ms) | 32.534 | 34.847 | +7.1% |
| Total p99 (ms) | 349.127 | 353.272 | +1.2% |
| Throughput (requests/s) | 11.894 | 11.822 | −0.6% |

Settled RSS ranges did not overlap: baseline 150,756–152,148 KiB and diagnostic 162,028–164,048 KiB. This is a measured regression, not a performance pass. One missing baseline mechanism is glibc heap trimming (`crates/cooker/src/main.rs:485,495–557,1379@546ca49d` and `crates/ck-wire/src/idle.rs@546ca49d`). No equivalent caller exists in the diagnostic source. Restore and test the existing parked-idle mechanism, then compare on/off and collect anonymous versus file-backed RSS before attributing the difference. Do not infer that trimming explains CPU, first-byte or all memory changes. Pool/alloc gates and final idle-host evidence remain open.

## Same-binary heap-trim ablation

`TRIM_ONLY=1 timeout 555 bash /var/tmp/cnx-perf-preflight/run-pairs.sh` measured one later diagnostic release binary. Its source is `7aefdbc` plus `/var/tmp/cnx-diagnostic-next-evidence/release-input.patch`; its binary hash is in `release-binary.sha256` beside the patch. The same observer library was loaded in both modes. Only the real `malloc_trim(0)` call was replaced by a no-op in the off mode; timer, wakeup, work, allocation policy and binary were unchanged. This isolates trim, not other changes since the baseline. Both warm-ups and all six measured runs completed 160 requests with zero failures. Host one-minute load ranged 1.32–2.28. Raw samples: `/var/tmp/cnx-perf-preflight/run.jsJ7Oa/{results.jsonl,host.txt,load.txt,*.rss.tsv}`.

| Settled memory/metric | Trim off | Trim on | Change |
| --- | ---: | ---: | ---: |
| Total RSS (KiB) | 163,488 | 158,908 | −2.8% |
| Anonymous RSS (KiB) | 21,592 | 17,072 | −20.9% |
| File RSS (KiB) | 23,692 | 23,564 | −0.5% |
| Shared-memory RSS (KiB) | 118,272 | 118,272 | 0.0% |
| Peak RSS (KiB) | 165,456 | 165,332 | −0.1% |
| Process CPU (s) | 3.60 | 3.56 | −1.1% |
| TTFB p50 (ms) | 16.211 | 16.079 | −0.8% |
| TTFB p99 (ms) | 29.307 | 30.021 | +2.4% |

The anonymous and total settled RSS ranges did not overlap. CPU, peak RSS, and latency ranges overlapped. Restored trim recovers about 4.4 MiB of settled anonymous heap on this workload; it did not show a distinct peak-memory, CPU or latency improvement. The 118,272 KiB shared part was unchanged in each of the six measured runs. Do not subtract this delta from the earlier v4-versus-baseline comparison as if the binaries or load windows were identical. The earlier structural performance regression and the final gates remain open.

## Current diagnostic comparison

`LATEST_PAIR=1 timeout 555 bash /var/tmp/cnx-perf-preflight/run-pairs.sh` completed against the same fixed baseline and a clean `df3dac3be2fbbeab81881b4e66e0babdb0104a59` source with trim restored. Rust 1.99.1, release profile, workload and pinning matched the initial run. `df3dac3-artifacts.sha256` verifies both binaries; `df3dac3-input.sha256` identifies the candidate lockfile and UI entry. Binaries measured 44,596,120 and 35,534,744 bytes. All eight runs had 160 successful requests and zero failures; measured medians exclude the two warm-ups. One-minute load was 1.11–2.39. Raw evidence: `/var/tmp/cnx-perf-preflight/run.J8aMtU/{results.jsonl,host.txt,load.txt,*.rss.tsv}`.

| Metric | Baseline median [min, max] | `df3dac3` median [min, max] |
| --- | ---: | ---: |
| Idle RSS (KiB) | 20,860 [20,832, 21,256] | 23,032 [22,924, 23,196] |
| VmHWM (KiB) | 157,716 [156,916, 157,828] | 167,376 [166,844, 167,928] |
| Settled RSS (KiB) | 150,448 [150,116, 151,932] | 159,356 [158,944, 161,676] |
| Settled anonymous RSS (KiB) | 16,776 [16,440, 18,196] | 17,136 [16,488, 19,304] |
| Settled file RSS (KiB) | 15,404 [15,400, 15,464] | 24,100 [23,948, 24,184] |
| Settled shared RSS (KiB) | 118,272 [118,272, 118,272] | 118,272 [118,272, 118,272] |
| Process CPU (s) | 3.230 [3.230, 3.230] | 3.570 [3.560, 3.700] |
| TTFB p50 (ms) | 15.150 [15.013, 15.509] | 15.857 [15.839, 15.877] |
| TTFB p99 (ms) | 33.060 [27.818, 46.936] | 29.456 [28.545, 33.287] |
| Total p99 (ms) | 348.037 [346.816, 354.032] | 347.926 [347.429, 351.056] |
| Throughput (requests/s) | 11.907 [11.904, 11.924] | 11.928 [11.899, 11.929] |

In this window, settled RSS was 5.92% higher and VmHWM 6.12% higher. Settled file RSS accounted for most of the observed median difference; anonymous ranges overlapped and shared RSS was identical in every run. CPU (+10.53%) and TTFB p50 (+4.67%) did not overlap; TTFB p99, total p99 and throughput did. These results do not isolate a specific code change or prove a pass.

## Mapping cross-check on the same binaries

`BENCH_SMAPS=1 LATEST_PAIR=1 timeout 555 bash /var/tmp/cnx-perf-preflight/run-pairs.sh` captured `/proc/<pid>/smaps` before timing and after settlement. The same hashed binaries, pinned workload and three alternating pairs completed with zero request failures; one-minute load was 0.81–2.06. Evidence: `/var/tmp/cnx-perf-preflight/run.L8tlQs/{results.jsonl,load.txt,host.txt,*.smaps}`.

| Metric | Baseline median [min, max] | `df3dac3` median [min, max] |
| --- | ---: | ---: |
| Idle RSS (KiB) | 20,936 [20,844, 20,936] | 16,228 [16,204, 16,256] |
| VmHWM (KiB) | 157,780 [157,052, 158,048] | 155,116 [154,548, 155,596] |
| Settled RSS (KiB) | 149,912 [149,852, 149,960] | 148,636 [148,328, 148,892] |
| Settled anonymous RSS (KiB) | 16,288 [16,216, 16,332] | 16,848 [16,528, 17,088] |
| Settled file RSS (KiB) | 15,356 [15,352, 15,364] | 13,528 [13,516, 13,532] |
| Process CPU (s) | 3.230 [3.210, 3.280] | 3.550 [3.510, 3.580] |
| TTFB p50 (ms) | 15.248 [14.655, 15.408] | 15.960 [15.729, 16.039] |

The per-map RSS sum agreed with settled `status` for every run. Both pools held 118,272 KiB throughout the measured settled samples. The executable's RX mapping held 9,168–9,172 KiB in the baseline and 8,160 KiB in the candidate. In this repeat, file-backed and total RSS went **down**, instead of reproducing the earlier increase. A preliminary single mapping pair (`maps-df3dac3.LDeqQT`) also differed in pool residency (16,252 vs 118,272 KiB), so it is not a matched estimate of the file-RSS delta. There are no per-map captures from the first window; the file-RSS increase cannot be attributed to a map or called fixed. CPU and median TTFB remained higher in both repeated windows. Profile the shared Claude path for the CPU/TTFB gap, and measure RSS with per-map capture and host memory state on the completed tree. Do not average across these windows or count the final performance gate as passed.

## Claude syscall diagnostics

The same hashed release binaries and pinned 160-request workload ran successfully under `strace -D -f -qq -c`, with 10 s settle and clean shutdown. `/var/tmp/cnx-perf-preflight/syscalls-df3dac3-v2.2AIW2v` records 102,206→164,553 total calls, including 24,146→71,500 `futex`, 4,151→13,122 `write`, and 22,240→27,709 `epoll_wait`. A separate descriptor-only write trace (`write-fds-df3dac3.gL9WOc`, `-s 0 -yy -e trace=write`) completed the same requests and clean shutdown. It counted eventfd writes 4,636→8,708 and service-log writes 166→4,334. Service-log lines were 166→324. The candidate still writes the provisional per-attempt log via multiple formatting writes in `crates/ck-server/src/log.rs:31–33@df3dac3`, in addition to ordinary request status logging. The observed counts include startup and shutdown; tracing changes scheduling. They are evidence for checking duplicate logging and task wakeups, not a CPU or latency breakdown. Replace the provisional log as required by OBS-1 and remeasure rather than adding a separate logging workaround. Only the candidate's unstripped `.text` was confirmed byte-identical; no matched symbolized profile was obtained.
