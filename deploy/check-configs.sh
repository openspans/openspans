#!/usr/bin/env bash
# `openspans check` on every config shipped in deploy/: compose, Kubernetes, Helm values.
# Usage: deploy/check-configs.sh [path/to/openspans]   (needs python3 with PyYAML; helm optional)
set -euo pipefail
cd "$(dirname "$0")/.."
bin=${1:-target/debug/openspans}
[ -x "$bin" ] || { cargo build -q -p openspans; }
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
mkdir "$tmp/secrets"
for k in langfuse_public_key langfuse_secret_key; do echo "x-$k" > "$tmp/secrets/$k"; done

# Pull config.yaml out of a ConfigMap document and point secrets_dir at the temp files.
extract() { # file-or-stdin-text out
  python3 -c '
import sys, yaml
for d in yaml.safe_load_all(sys.stdin):
    if d and d.get("kind") == "ConfigMap" and "config.yaml" in d.get("data", {}):
        cfg = yaml.safe_load(d["data"]["config.yaml"])
        if cfg.get("server", {}).get("secrets_dir"):
            cfg["server"]["secrets_dir"] = sys.argv[1]
        yaml.safe_dump(cfg, open(sys.argv[2], "w"))
' "$tmp/secrets" "$1"
}

"$bin" check --config deploy/compose/e2e/config.yaml
# The demo is one self-contained file: its router config is the compose file's `openspans` config.
python3 -c 'import sys, yaml; open(sys.argv[1], "w").write(yaml.safe_load(sys.stdin)["configs"]["openspans"]["content"])' \
  "$tmp/demo.yaml" < deploy/compose/demo/docker-compose.yml
"$bin" check --config "$tmp/demo.yaml"
extract "$tmp/k8s.yaml" < deploy/k8s/configmap.yaml
"$bin" check --config "$tmp/k8s.yaml"
if command -v helm >/dev/null; then
  for v in deploy/helm/openspans/ci/*.yaml deploy/helm/openspans/values.yaml; do
    rm -f "$tmp/helm.yaml"
    helm template t deploy/helm/openspans -f "$v" 2>/dev/null | extract "$tmp/helm.yaml"
    if [ -f "$tmp/helm.yaml" ]; then echo "helm $v"; "$bin" check --config "$tmp/helm.yaml"; fi
  done
fi
