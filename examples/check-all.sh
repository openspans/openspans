#!/usr/bin/env bash
# Validate every example config with `openspans check`.
# Usage: examples/check-all.sh [path/to/openspans]   (default: cargo run, or target/debug)
set -euo pipefail
cd "$(dirname "$0")"
bin=${1:-}
if [ -z "$bin" ]; then
  if [ -x ../target/debug/openspans ]; then bin=../target/debug/openspans
  elif command -v openspans >/dev/null; then bin=openspans
  else (cd .. && cargo build -q -p openspans); bin=../target/debug/openspans; fi
fi
# References the examples use; the values are placeholders (check never sends anything).
export LANGFUSE_PUBLIC_KEY=pk LANGFUSE_SECRET_KEY=sk DD_API_KEY=k \
  AWS_ACCESS_KEY_ID=a AWS_SECRET_ACCESS_KEY=s SLACK_WEBHOOK=https://hooks.slack.com/services/T/B/x \
  PII_KEY=$(printf '0123456789abcdef0123456789abcdef' | base64) ACME_KEY=acme-key BETA_KEY=beta-key
for f in *.yaml vs-collector/openspans.yaml; do "$bin" check --config "$f"; done
