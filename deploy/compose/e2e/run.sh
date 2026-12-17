#!/usr/bin/env bash
# End-to-end: telemetrygen -> openspans -> Jaeger + OTel Collector + Phoenix.
set -euo pipefail
cd "$(dirname "$0")"

E2E_SERVICE="e2e-$(date +%s)-$RANDOM"
export E2E_SERVICE
export E2E_TRACES=5
DC="docker compose -f docker-compose.yml"

cleanup() {
  rc=$?
  if [ "$rc" -ne 0 ]; then
    echo "--- FAILED (rc=$rc); logs follow ---" >&2
    $DC logs --no-color --tail=100 >&2 || true
  fi
  $DC --profile gen down -v --remove-orphans >/dev/null 2>&1 || true
  exit "$rc"
}
trap cleanup EXIT

wait_for() { # description, tries, command...
  local what=$1 tries=$2; shift 2
  for _ in $(seq "$tries"); do
    if "$@" >/dev/null 2>&1; then echo "ok: $what"; return 0; fi
    sleep 2
  done
  echo "timeout waiting for: $what" >&2
  return 1
}

$DC build openspans
$DC up -d openspans jaeger phoenix collector

wait_for "router /readyz" 60 curl -fsS http://localhost:18888/readyz
wait_for "jaeger api" 60 curl -fsS http://localhost:16686/api/services
wait_for "phoenix healthy" 90 curl -fsS http://localhost:16006/healthz

$DC --profile gen run --rm telemetrygen

jaeger_count() {
  curl -fsS "http://localhost:16686/api/traces?service=${E2E_SERVICE}&limit=50" \
    | python3 -c 'import json,sys; print(len(json.load(sys.stdin).get("data",[])))'
}
jaeger_has_traces() { [ "$(jaeger_count)" -ge "$E2E_TRACES" ]; }
wait_for "jaeger has $E2E_TRACES traces for $E2E_SERVICE" 30 jaeger_has_traces

collector_has_service() { local out; out=$($DC logs --no-color collector 2>&1); [[ $out == *"$E2E_SERVICE"* ]]; }
wait_for "collector saw $E2E_SERVICE" 30 collector_has_service

# Use Jaeger's trace IDs for this unique service. A healthy receiver that just
# acknowledges requests must not pass, nor should spans from an earlier run.
expected=$(curl -fsS "http://localhost:16686/api/traces?service=${E2E_SERVICE}&limit=50" |
  python3 -c 'import json,sys; print(" ".join(t["traceID"] for t in json.load(sys.stdin)["data"]))')
PHOENIX_BODY=$(mktemp)
phoenix_has_traces() {
  phoenix_status=$(curl -sS -o "$PHOENIX_BODY" -w '%{http_code}' \
    'http://localhost:16006/v1/projects/default/spans?limit=200') || return 1
  [ "$phoenix_status" = 200 ] || return 1
  python3 -c '
import json, sys
expected = {int(t, 16) for t in sys.argv[1].split()}
stored = {int(s["context"]["trace_id"], 16) for s in json.load(open(sys.argv[3]))["data"]}
sys.exit(0 if len(expected) >= int(sys.argv[2]) and expected <= stored else 1)
' "$expected" "$E2E_TRACES" "$PHOENIX_BODY"
}
wait_for "phoenix holds $E2E_TRACES traces for $E2E_SERVICE" 45 phoenix_has_traces || {
  echo "phoenix: last HTTP status ${phoenix_status:-none}; last body (first 2000 bytes):" >&2
  head -c 2000 "$PHOENIX_BODY" >&2 || true
  echo >&2
  exit 1
}

# A sample's value, e.g. sample 'router_received_spans_total{receiver="otlp_http",tenant="default"}'
metrics_have() { # a regex over a whole sample line whose value must be > 0
  curl -fsS http://localhost:19464/metrics | grep -E "$1" | awk '$NF > 0 {f=1} END {exit !f}'
}
wait_for "router received spans" 15 metrics_have '^router_received_spans_total\{'
for dest in jaeger phoenix collector; do
  wait_for "router delivered spans to $dest" 60 \
    metrics_have "^router_spans_total\\{destination=\"$dest\",outcome=\"delivered\"\\}"
done
echo "E2E PASSED"
