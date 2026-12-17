#!/usr/bin/env bash
# Run the two-destination release fixture on one router CPU.
set -euo pipefail
cd "$(dirname "$0")/../.."
export CONFIG=${CONFIG:-deploy/bench/config-tuned.yaml}
scenario=${1:-all}
seconds=${2:-20}
[[ $seconds =~ ^[1-9][0-9]*$ ]] || { echo "expected positive seconds" >&2; exit 2; }

run() {
  local name=$1 rate=$2 minimum=$3 bound=$4
  echo "== $name =="
  deploy/bench/run.sh 0 "$rate" "$seconds" |
    awk -v scenario="$name" -v minimum="$minimum" -v bound="$bound" '
      { print }
      /^achieved rate/ { rate=$4; failed=$9; accepted=substr($6,2) }
      /^delivered sink0 / { plain=$4 }
      /^delivered sink1 / { redacted=$4 }
      /^ingest-to-send/ { p95=$9 }
      /^router_spans_total\{destination="plain",outcome="dropped_overflow"\}/ { dropped=$2 }
      END {
        overflow = scenario == "overflow"
        if (plain !~ /^[0-9]+$/ || redacted !~ /^[0-9]+$/ ||
            rate !~ /^[0-9]+$/ || rate+0 < minimum || failed != "0" || accepted+0 <= 0 ||
            plain != (overflow ? 0 : accepted) || redacted != accepted ||
            dropped+0 != (overflow ? accepted : 0) || p95 !~ /^[0-9]+$/ || p95+0 > bound) {
          print "FAIL: check " scenario " delivery counts, minimum " minimum " spans/s and p95 <= " bound " ms"
          exit 1
        }
      }'
}

case "$scenario" in
  steady) run steady 5000 4900 50 ;;
  saturation) run saturation 40000 5000 500 ;;
  overflow)
    # A queue smaller than one export must drop and account for every plain span.
    tmp=$(mktemp)
    trap 'rm -f "$tmp"' EXIT
    sed '/^  plain:/s/allow_private: true/queue: {max_bytes: 1}, &/' "$CONFIG" > "$tmp"
    CONFIG=$tmp run overflow 5000 4900 50 ;;
  all)
    for name in steady saturation overflow; do deploy/bench/stress.sh "$name" "$seconds"; done ;;
  *) echo "usage: $0 [steady|saturation|overflow|all] [seconds]" >&2; exit 2 ;;
esac
