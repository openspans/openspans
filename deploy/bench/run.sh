#!/usr/bin/env bash
# usage: deploy/bench/run.sh <cpus: 0 | 0-3> <rate> [seconds]
set -euo pipefail
cpus=$1; rate=$2; secs=${3:-20}
cd "$(dirname "$0")/../.."
config=${CONFIG:-deploy/bench/config.yaml}
bin=${BIN:-target/release}
loadbin=target/release/examples/load
url=http://127.0.0.1:24318
metrics=http://127.0.0.1:29464
ready() { curl --max-time 1 -fs http://127.0.0.1:28888/readyz >/dev/null; }
if ready; then echo "benchmark admin port already occupied" >&2; exit 1; fi
taskset -c "$cpus" "$bin/openspans" run --config "$config" >&2 &
pid=$!
trap 'kill "$pid" 2>/dev/null || true; wait "$pid" || true' EXIT
for _ in {1..100}; do
  kill -0 "$pid" || exit 1
  if ready; then break; fi
  sleep 0.1
done
if ! ready || ! kill -0 "$pid"; then echo "router did not start" >&2; exit 1; fi
others=$(nproc)
load_cpus=()
if (( others > 1 )); then load_cpus=(taskset -c "1-$((others-1))"); fi
timeout "$((secs + 30))" "${load_cpus[@]}" "$loadbin" --metrics "$metrics" --url "$url" --rate "$rate" --seconds "$secs" --clients 8 --sinks 2 --sink-port 19001
kill -0 "$pid"
curl -fs --max-time 3 "$metrics/metrics" | grep '^router_spans_total{'
