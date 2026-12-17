#!/usr/bin/env bash
# Enforce the chart's NetworkPolicy on kind (kindnet, kind >= v0.24, enforces it): from a pod in
# another namespace, metrics (9464) are reachable when `metricsFrom` names it, the admin port
# (8888) is refused until `adminFrom` names it, and the pod is Ready (kubelet probes use 8888).
# Needs kind, kubectl, helm and docker. Builds the router image as $IMAGE unless SKIP_BUILD is set.
set -euo pipefail
cd "$(dirname "$0")/../.."
CLUSTER=${CLUSTER:-openspans-policy}
IMAGE=${IMAGE:-openspans:kind}
CURL_IMAGE=curlimages/curl:8.10.1
NS=openspans-policy
KEEP=${KEEP:-0}

# shellcheck disable=SC2329
cleanup() {
  rc=$?
  [ -z "${KIND_CONFIG:-}" ] || rm -f "$KIND_CONFIG"
  if [ "$rc" -ne 0 ]; then
    kubectl -n "$NS" get pods,networkpolicy -o wide >&2 || true
    kubectl -n "$NS" logs deploy/t-openspans --tail=60 >&2 || true
  fi
  if [ "$KEEP" != 1 ]; then kind delete cluster --name "$CLUSTER" >/dev/null 2>&1 || true; fi
  exit "$rc"
}
trap cleanup EXIT

# CI sets KIND_REGISTRY_MIRROR so the node pulls Docker Hub images (curl) through a mirror.
# (Only the router image is side-loaded: `kind load` of a multi-platform pull can fail to import.)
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
[[ " $(kind get clusters | tr '\n' ' ') " == *" $CLUSTER "* ]] || kind create cluster --name "$CLUSTER" "${CREATE_ARGS[@]}" --wait 120s
[ -n "${SKIP_BUILD:-}" ] || docker build -t "$IMAGE" .
kind load docker-image "$IMAGE" --name "$CLUSTER"
kubectl create namespace "$NS"
kubectl create namespace monitoring
kubectl -n "$NS" run inside --image="$CURL_IMAGE" --restart=Never --command -- sleep 3600
kubectl -n monitoring run outside --image="$CURL_IMAGE" --restart=Never --command -- sleep 3600

install() { # extra helm args
  helm upgrade --install t deploy/helm/openspans -n "$NS" --wait --timeout 150s \
    --set replicaCount=1 --set pdb.enabled=false \
    --set image.repository="${IMAGE%%:*}" --set image.tag="${IMAGE##*:}" --set image.pullPolicy=Never \
    --set networkPolicy.enabled=true \
    --set 'networkPolicy.metricsFrom[0].namespaceSelector.matchLabels.kubernetes\.io/metadata\.name=monitoring' \
    "$@"
}
# --wait returns once the pod is Ready: the probes reached 8888 through the policy.
install
kubectl -n "$NS" wait --for=condition=Ready pod/inside --timeout=120s
kubectl -n monitoring wait --for=condition=Ready pod/outside --timeout=120s
IP=$(kubectl -n "$NS" get pod -l app.kubernetes.io/name=openspans -o jsonpath='{.items[0].status.podIP}')

# probe <from-namespace> <pod> <port> <path>: prints the HTTP status, or 000 when refused/timed out.
probe() {
  kubectl -n "$1" exec "$2" -- curl -s -m 4 -o /dev/null -w '%{http_code}' "http://$IP:$3$4" 2>/dev/null || true
}
# expect <want> <from-namespace> <pod> <port> <path>: allowed rules may take a moment to program.
expect() {
  local want=$1 got=""
  for _ in $(seq 1 15); do
    got=$(probe "${@:2}")
    if [ "$want" = 200 ] && [ "$got" = 200 ]; then break; fi
    if [ "$want" = refused ] && [ "$got" = 000 ]; then break; fi
    sleep 2
  done
  if { [ "$want" = 200 ] && [ "$got" = 200 ]; } || { [ "$want" = refused ] && [ "$got" = 000 ]; }; then
    echo "ok   $want: $2/$3 -> :$4$5"
  else
    echo "FAIL want $want, got $got: $2/$3 -> :$4$5" >&2
    return 1
  fi
}

expect 200 "$NS" inside 8888 /healthz        # own namespace reaches admin
expect 200 "$NS" inside 9464 /metrics        # ... and metrics
expect 200 monitoring outside 9464 /metrics  # metricsFrom
expect refused monitoring outside 8888 /healthz  # metricsFrom does not reach admin

install --set 'networkPolicy.adminFrom[0].namespaceSelector.matchLabels.kubernetes\.io/metadata\.name=monitoring'
expect 200 monitoring outside 8888 /healthz  # adminFrom
expect 200 monitoring outside 9464 /metrics
