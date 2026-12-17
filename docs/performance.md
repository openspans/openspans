# Performance

## Run the stress scenarios

On an idle Linux host with CPU 0 available, at least one other CPU, Bash, curl,
awk, taskset and timeout, run from the repository root. No vendor account or
Docker is needed. The scripts use loopback ports 24318, 28888, 29464, 19001
and 19002. Run one scenario at a time.

```sh
cargo build --locked --release -p openspans --bins --example load
deploy/bench/stress.sh                   # all three, 20 seconds of traffic each
deploy/bench/stress.sh steady 60         # or pick a scenario and duration
deploy/bench/stress.sh saturation 60
deploy/bench/stress.sh overflow 60
```

[stress.sh](../deploy/bench/stress.sh) starts a fresh release binary for each
scenario. It returns nonzero on startup failure, timeout, failed requests,
unexpected delivery counts or a missed performance threshold. The overload
scenario intentionally offers more than one CPU is expected to sustain.
The thresholds are regression checks for this fixture. Host contention can
cause a failure even when counts match.

| Scenario | Target spans/s | Minimum achieved | Send p95 ceiling | Required outcome |
|---|---:|---:|---:|---|
| steady | 5,000 | 4,900 | 50 ms | Both receivers count every accepted span |
| saturation | 40,000 | 5,000 | 500 ms | Both receivers count every accepted span |
| overflow | 5,000 | 4,900 | 50 ms | All plain spans counted as overflow, all redacted spans delivered |

The [stress config](../deploy/bench/config-tuned.yaml) assumes a local collector
with spare concurrency. For overflow, the script temporarily reduces the plain
queue to one byte. The load tool waits ten extra seconds for the missing spans.
The fault tests queue isolation without relying on the timing of a slow server.

## Compare builds and configurations

The general benchmark reports measurements without enforcing the stress thresholds.
Use the same load binary for both builds. Set `BIN` to a directory containing
another `openspans` executable. Custom configs must use the benchmark ports.

```sh
deploy/bench/run.sh 0 5000 8
BIN=/path/to/baseline deploy/bench/run.sh 0 5000 8
CONFIG=deploy/bench/config-tuned.yaml deploy/bench/run.sh 0 40000 15
```

The [load tool](../crates/openspans/examples/load.rs) runs eight clients cycling
64 synthetic OTLP/HTTP protobuf exports of 100 GenAI chat spans. Each includes
a message with an email and phone number. The plain destination receives the
original bytes. The other applies all eight built-in PII patterns. Two local
HTTP servers decompress, decode and count the spans. Counts alone cannot detect
a duplicate replacing a missing span. Integration and acceptance tests separately
check byte preservation and redaction.

The HTTP answer percentiles measure each request. Send percentiles are upper
bounds from `router_ingest_to_send_seconds`. Check the printed
`router_spans_total` outcomes as well. See the [one-core results](performance-audit.md)
for CPU, memory, delivery and configuration trade-offs.
