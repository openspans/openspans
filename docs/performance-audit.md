# One-core OTLP fan-out measurements

On the same default configuration at 5,000 spans/s, median router CPU per
accepted span fell **8.4%**. Each receiver decoded all 122,400 spans per build.

| Build | CPU µs/span (median, range) | HTTP answer p95 | Send p95 upper bound | Peak RSS |
|---|---:|---:|---:|---:|
| main at `846828a` | 95.8 (91.9–96.8) | 10.5 ms | 50 ms | 16.2 MiB |
| optimized | 87.7 (87.7–88.0) | 9.3 ms | 50 ms | 15.8 MiB |

Two changes shipped together. The router moves decoded spans to the final
passthrough destination and clones only for additional consumers. Phone, card
and IBAN regexes skip fields with no ASCII digit. Every alternative of these
expressions requires one. Property tests compare the guarded and unguarded
patterns on Unicode input across mask, hash and removal. The measurement
covers both changes together.

## Saturation and queue isolation

The baseline on `846828a` accepted 101,400 spans in an eight-second overload
trial with zero failed requests. Plain received 41,900, with exactly 59,500
counted as overflow. Redacted received all 101,400. Under received acknowledgements,
always check each destination's counters and receiver counts alongside ingress.

The [tuned configuration](../deploy/bench/config-tuned.yaml) gives plain 16
concurrent sends and redacted a 1 ms batch wait. Across three 15-second trials
at a 40,000 spans/s target, both receivers counted **611,100 of 611,100**.
Achieved rates ranged from 12,690 to 14,462 spans/s. The median send p95 bucket
was 250 ms, the worst 500 ms. Peak RSS ranged from 38 to 55 MiB. The load
generator waits for each response per client, so the offered target exceeds
what this system actually processed.

An identity route sends one export per permit, while a transformed route can
combine exports. Try more concurrency where the passthrough queue fills and
the receiver has headroom. Check 429s, retry rates and queue bytes before
rolling out. Shorter linger can increase request volume. Both settings remain
opt-in. There is no guarantee of lossless delivery under arbitrary overload.

## Method and limitations

[Individual runs](performance-runs.csv) are in execution order. On a shared
Linux 6.8 x86-64 VM (QEMU AMD EPYC-Rome), Rust 1.97 release with thin LTO,
the router ran on CPU 0 and the load tool on CPUs 1–15. The first six trials
alternate builds in pairs for eight seconds per process, with no warmup
excluded. The last three use the optimized build with the tuned destination
settings. Some trials overlapped compilation on other CPUs. The scripts now
use dedicated loopback ports to avoid traffic from unrelated OTLP clients.

CPU µs/span = user plus system ticks from `/proc/$pid/stat` × 10,000 (100 Hz)
divided by accepted spans, including startup and drain. Peak RSS is `VmHWM`
before shutdown. Loopback TX is the host-wide byte delta over the load invocation.
The generator may tick past the deadline and waits up to ten seconds for delivery.
Send latency covers successful deliveries, after decode through receiver response,
aggregated over both sinks. A missing span contributes no latency sample.

The original profile on `83def86` sampled only the router at saturation
(`perf record -e cpu-clock:u -F 799 -p "$pid" -- sleep 9`). Of 6,844 flat
samples, 15.0% were in regex-automata or Aho-Corasick, 10.6% in router PII
symbols and 9.5% in malloc, cfree or realloc. 41.8% were unresolved.
These short local HTTP tests do not establish sustainable throughput for
other payloads, gRPC, remote TLS or vendor receivers.

See [performance](performance.md) for reproduction and stress checks.

## On-demand checks

One complete `deploy/bench/stress.sh all 20` run on dedicated ports produced
the following counts. No HTTP request failed. The overflow run deliberately
excludes plain from successful delivery latency.

| Scenario | Accepted/s | Accepted | Plain | Redacted | Plain overflow | Send p95 ≤ ms |
|---|---:|---:|---:|---:|---:|---:|
| steady | 5,003 | 100,800 | 100,800 | 100,800 | 0 | 25 |
| saturation | 15,513 | 311,100 | 311,100 | 311,100 | 0 | 250 |
| overflow | 5,003 | 100,800 | 0 | 100,800 | 100,800 | 25 |

A separate steady run during a Docker build delivered all 99,500 spans but
failed the 50 ms gate with a 250 ms p95 upper bound. Reserve CPU for a
comparable latency check.
