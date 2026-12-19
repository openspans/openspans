#!/usr/bin/env bash
# Deploy the manifests on kind with an in-cluster Jaeger and assert a trace arrives.
set -euo pipefail
cd "$(dirname "$0")"
ROOT=$(cd ../.. && pwd)
CLUSTER=${CLUSTER:-openspans-test}
IMAGE=${IMAGE:-openspans:kind}
NS=openspans-test
SVC="kind-$(date +%s)-$RANDOM"
KEEP=${KEEP:-0}

# shellcheck disable=SC2329
cleanup() {
  rc=$?
  [ -z "${KIND_CONFIG:-}" ] || rm -f "$KIND_CONFIG"
  [ -z "${TMP:-}" ] || rm -rf "$TMP"
  [ -z "${PF_PID:-}" ] || kill "$PF_PID" 2>/dev/null || true
  if [ "$rc" -ne 0 ]; then
    kubectl -n "$NS" get pods -o wide >&2 || true
    kubectl -n "$NS" logs deploy/openspans --tail=80 >&2 || true
    kubectl -n "$NS" logs deploy/jaeger --tail=40 >&2 || true
  fi
  if [ "$KEEP" != 1 ]; then kind delete cluster --name "$CLUSTER" >/dev/null 2>&1 || true; fi
  exit "$rc"
}
trap cleanup EXIT

# CI sets KIND_REGISTRY_MIRROR to pull node pod images without anonymous Docker Hub tokens.
KIND_CONFIG=""
CREATE_ARGS=()
if [ -n "${KIND_REGISTRY_MIRROR:-}" ]; then
  KIND_CONFIG=$(mktemp)
  cat > "$KIND_CONFIG" <<YAML
kind: Cluster
apiVersion: kind.x-k8s.io/v1alpha4
containerdConfigPatches:
  - |-
    [plugins."io.containerd.grpc.v1.cri".registry.mirrors."docker.io"]
      endpoint = ["${KIND_REGISTRY_MIRROR}"]
YAML
  CREATE_ARGS=(--config "$KIND_CONFIG")
fi
[[ " $(kind get clusters | tr "\n" " ") " == *" $CLUSTER "* ]] || kind create cluster --name "$CLUSTER" "${CREATE_ARGS[@]}" --wait 120s
[ -n "${SKIP_BUILD:-}" ] || docker build -t "$IMAGE" "$ROOT"
kind load docker-image "$IMAGE" --name "$CLUSTER"

kubectl create namespace "$NS" --dry-run=client -o yaml | kubectl apply -f -

# Jaeger all-in-one, OTLP enabled.
kubectl -n "$NS" apply -f - <<YAML
apiVersion: apps/v1
kind: Deployment
metadata: {name: jaeger}
spec:
  replicas: 1
  selector: {matchLabels: {app: jaeger}}
  template:
    metadata: {labels: {app: jaeger}}
    spec:
      containers:
        - name: jaeger
          image: jaegertracing/all-in-one:1.62.0
          env: [{name: COLLECTOR_OTLP_ENABLED, value: "true"}]
          ports: [{containerPort: 16686}, {containerPort: 4318}]
---
apiVersion: v1
kind: Service
metadata: {name: jaeger}
spec:
  selector: {app: jaeger}
  ports:
    - {name: ui, port: 16686}
    - {name: otlp-http, port: 4318}
YAML

# Manifests, with the image swapped to the locally built one and config patched to route to Jaeger.
TMP=$(mktemp -d)
cp ./*.yaml "$TMP"/
cat > "$TMP/configmap.yaml" <<YAML
apiVersion: v1
kind: ConfigMap
metadata: {name: openspans-config}
data:
  config.yaml: |
    server:
      otlp_http: 0.0.0.0:4318
      otlp_grpc: 0.0.0.0:4317
      admin: 0.0.0.0:8888
      metrics: 0.0.0.0:9464
    destinations:
      jaeger:
        preset: jaeger
        url: http://jaeger:4318
        allow_private: true
    routing:
      default: {to: [jaeger]}
YAML
sed -i "s#get\.openspans\.com/openspans/openspans:[0-9.]*#${IMAGE}#; s#imagePullPolicy: IfNotPresent#imagePullPolicy: Never#" "$TMP/deployment.yaml"
kubectl -n "$NS" apply -k "$TMP"
# The shipped NetworkPolicy allows only DNS and 443 egress; opt in to the test's in-cluster Jaeger.
kubectl -n "$NS" apply -f - <<YAML
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata: {name: openspans-jaeger}
spec:
  podSelector: {matchLabels: {app.kubernetes.io/name: openspans}}
  policyTypes: [Egress]
  egress:
    - to:
        - podSelector: {matchLabels: {app: jaeger}}
      ports:
        - {protocol: TCP, port: 4318}
YAML
kubectl -n "$NS" rollout status deploy/jaeger --timeout=180s
kubectl -n "$NS" rollout status deploy/openspans --timeout=180s

kubectl -n "$NS" delete job telemetrygen --ignore-not-found
kubectl -n "$NS" apply -f - <<YAML
apiVersion: batch/v1
kind: Job
metadata: {name: telemetrygen}
spec:
  backoffLimit: 3
  template:
    spec:
      restartPolicy: Never
      containers:
        - name: gen
          image: ghcr.io/open-telemetry/opentelemetry-collector-contrib/telemetrygen:v0.111.0
          args: [traces, --otlp-insecure, --otlp-http, --otlp-endpoint=openspans:4318, --service=${SVC}, --traces=5]
YAML
kubectl -n "$NS" wait --for=condition=complete job/telemetrygen --timeout=120s

# Query Jaeger from the runner through a port-forward (no extra pod image to pull).
PF_PID=""
kubectl -n "$NS" port-forward --address 127.0.0.1 svc/jaeger 16686:16686 >/dev/null 2>&1 &
PF_PID=$!
for _ in $(seq 30); do
  if curl -fsS "http://127.0.0.1:16686/api/traces?service=${SVC}&limit=50" | grep -q '"traceID"'; then
    echo "KIND TEST PASSED: trace for $SVC found in Jaeger"
    exit 0
  fi
  sleep 2
done
echo "trace for $SVC not found in Jaeger" >&2
exit 1
