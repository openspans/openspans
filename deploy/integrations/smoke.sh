#!/usr/bin/env bash
# Smoke test of one destination integration: `smoke.sh <name>` (names: see the `case` at the end).
#
# Tier 1 (self-hosted, no account): start the real backend in Docker, point openspans at it,
# send traces with telemetrygen (OTLP/HTTP and gRPC) plus one OTLP/JSON span carrying gen_ai.*
# attributes, ask the backend's own API whether it holds them, and check that the router counted
# every span delivered and none dropped.
# Tier 2 (`saas-<name>`, needs an account): runs only when the secrets are set; `check --probe`,
# one trace, and a read-back where the vendor has a simple API. Secret names: docs/integrations.md.
#
# Needs: docker, curl, python3, and the binary ($OPENSPANS, default target/release/openspans).
# Writes one line to $GITHUB_STEP_SUMMARY (or stdout): integration, result, what was asserted.
set -euo pipefail

NAME=${1:?usage: smoke.sh <integration>}
HERE=$(cd "$(dirname "$0")" && pwd)
BIN=${OPENSPANS:-$HERE/../../target/release/openspans}
TELEMETRYGEN=ghcr.io/open-telemetry/opentelemetry-collector-contrib/telemetrygen:v0.111.0
TMP=$(mktemp -d)
SVC="smoke-${NAME//[^a-z0-9]/-}-$RANDOM"   # every service name of this run starts with it
TRACE_ID=$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')
SPAN_ID=$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')
# the router's ports (host side)
HTTP=14318 GRPC=14317 ADMIN=18888 METRICS=19464
DESTS=()    # destination names in the config: each must have every span delivered
ASSERTED="" # what the backend check proved (for the summary)
ROUTER_PID=""
BG=()       # helper processes (a receiver, a subscriber) to stop at exit

summary() { # result, detail
  local line="| $NAME | $1 | $2 |"
  echo "$line"
  [ -z "${GITHUB_STEP_SUMMARY:-}" ] || echo "$line" >>"$GITHUB_STEP_SUMMARY"
}
cleanup() {
  local rc=$?
  # what each destination answered, asked while the router still runs
  if [ "$rc" -ne 0 ]; then curl -fsS "http://localhost:$METRICS/metrics" 2>/dev/null | grep -E '^router_(spans|requests)_total[{]' >&2 || true; fi
  if [ -n "$ROUTER_PID" ]; then kill "$ROUTER_PID" 2>/dev/null && wait "$ROUTER_PID" 2>/dev/null || true; fi
  if [ "${#BG[@]}" -gt 0 ]; then kill "${BG[@]}" 2>/dev/null || true; fi
  if [ "$rc" -ne 0 ]; then
    echo "--- FAILED (rc=$rc) ---" >&2
    tail -n 40 "$TMP/router.log" >&2 2>/dev/null || true
    for c in $(docker ps -aq --filter "name=smoke-$NAME-" 2>/dev/null); do
      echo "--- container $(docker inspect -f '{{.Name}}' "$c") ---" >&2
      docker logs --tail 40 "$c" >&2 2>&1 || true
    done
    summary FAIL "${ASSERTED:-failed before the backend check passed: see the job log}"
  fi
  # shellcheck disable=SC2046
  docker rm -f $(docker ps -aq --filter "name=smoke-$NAME-") >/dev/null 2>&1 || true
  rm -rf "$TMP"
  exit "$rc"
}
trap cleanup EXIT

wait_for() { # description, tries (2s apart), command...
  local what=$1 tries=$2
  shift 2
  for _ in $(seq "$tries"); do
    if "$@" >/dev/null 2>&1; then echo "ok: $what"; return 0; fi
    sleep 2
  done
  echo "timeout waiting for: $what" >&2
  return 1
}
run() { # a backend container: run <suffix> <docker run args...>
  local n=$1
  shift
  docker run -d --name "smoke-$NAME-$n" "$@" >/dev/null
}

start_router() {
  "$BIN" check --config "$TMP/config.yaml"
  "$BIN" run --config "$TMP/config.yaml" >"$TMP/router.log" 2>&1 &
  ROUTER_PID=$!
  wait_for "router /readyz" 30 curl -fsS "http://localhost:$ADMIN/readyz"
}

# 3 traces over OTLP/HTTP, 3 over gRPC (telemetrygen), then one gen_ai span as OTLP/JSON
send() {
  local gen=(docker run --rm --network host "$TELEMETRYGEN" traces --otlp-insecure --traces=3)
  # telemetrygen is chatty: its log is shown only if it fails
  "${gen[@]}" --otlp-endpoint="localhost:$HTTP" --otlp-http --service="$SVC-http" >"$TMP/tg.log" 2>&1 || { cat "$TMP/tg.log" >&2; return 1; }
  "${gen[@]}" --otlp-endpoint="127.0.0.1:$GRPC" --service="$SVC-grpc" >"$TMP/tg.log" 2>&1 || { cat "$TMP/tg.log" >&2; return 1; }
  local now
  now=$(date +%s%N)
  curl -fsS -X POST "http://localhost:$HTTP/v1/traces" -H 'content-type: application/json' -d @- <<EOF
{"resourceSpans":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"$SVC-genai"}}]},
"scopeSpans":[{"scope":{"name":"smoke"},"spans":[{"traceId":"$TRACE_ID","spanId":"$SPAN_ID",
"name":"chat smoke-model","kind":3,"startTimeUnixNano":"$((now - 1500000000))","endTimeUnixNano":"$now",
"attributes":[{"key":"gen_ai.system","value":{"stringValue":"openai"}},
{"key":"gen_ai.operation.name","value":{"stringValue":"chat"}},
{"key":"gen_ai.request.model","value":{"stringValue":"smoke-model"}},
{"key":"gen_ai.usage.input_tokens","value":{"intValue":"12"}},
{"key":"gen_ai.usage.output_tokens","value":{"intValue":"34"}}],"status":{"code":1}}]}]}]}
EOF
  echo
}

metric_sum() { # a regex over sample lines of the router's /metrics
  curl -fsS "http://localhost:$METRICS/metrics" | awk -v re="$1" '$0 ~ re {s += $NF} END {print s + 0}'
}
# (a function, so that wait_for reads the count again on each try)
delivered() { # destination, spans
  [ "$(metric_sum "^router_spans_total[{]destination=\"$1\",outcome=\"delivered\"[}]")" -eq "$2" ]
}
# The router counts what it received, and every destination delivered all of it: nothing dropped.
assert_delivered() {
  local want=13 received d bad
  received=$(metric_sum '^router_received_spans_total[{]')
  [ "$received" -eq "$want" ] || { echo "router received $received spans, sent $want" >&2; return 1; }
  for d in "${DESTS[@]}"; do
    wait_for "router delivered $want spans to $d" 30 delivered "$d" "$want"
    # shellcheck disable=SC2016
    bad=$(curl -fsS "http://localhost:$METRICS/metrics" |
      awk -v d="destination=\"$d\"" '/^router_spans_total\{/ && index($0, d) && !/outcome="delivered"/ && $NF > 0')
    [ -z "$bad" ] || { echo "$d dropped spans: $bad" >&2; return 1; }
  done
  ASSERTED+="; router delivered $want/$want spans to ${DESTS[*]}, no drops"
}

# ---------------------------------------------------------------------------------------------
# Tier 1. Each integration has up_<n> (start the backend), cfg_<n> (write $TMP/config.yaml and set
# DESTS) and check_<n> (ask the backend; return non-zero if it does not hold the spans).

write_config() { # destinations as YAML on stdin (indented 2), then the route to DESTS
  {
    printf 'server: {otlp_http: "127.0.0.1:%s", otlp_grpc: "127.0.0.1:%s", admin: "127.0.0.1:%s", metrics: "127.0.0.1:%s"}\n' "$HTTP" "$GRPC" "$ADMIN" "$METRICS"
    echo "destinations:"
    cat
    printf 'routing:\n  default:\n    to: [%s]\n' "$(IFS=,; echo "${DESTS[*]}")"
  } >"$TMP/config.yaml"
}

# --- jaeger
up_jaeger() { run jaeger -p 16686:16686 -p 14320:4318 jaegertracing/all-in-one:1.62.0
  wait_for "jaeger api" 60 curl -fsS http://localhost:16686/api/services; }
cfg_jaeger() { DESTS=(jaeger); write_config <<EOF
  jaeger: {preset: jaeger, url: "http://localhost:14320", allow_private: true}
EOF
}
check_jaeger() {
  wait_for "jaeger holds 3 http and 3 grpc traces and the gen_ai span" 45 bash -c "
    [ \"\$(curl -fsS 'http://localhost:16686/api/traces?service=$SVC-http&limit=50' | python3 -c 'import json,sys; print(len(json.load(sys.stdin)[\"data\"]))')\" -ge 3 ] &&
    [ \"\$(curl -fsS 'http://localhost:16686/api/traces?service=$SVC-grpc&limit=50' | python3 -c 'import json,sys; print(len(json.load(sys.stdin)[\"data\"]))')\" -ge 3 ] &&
    curl -fsS 'http://localhost:16686/api/traces/$TRACE_ID' | grep -q smoke-model"
  ASSERTED="Jaeger API: 3+3 traces by service, trace $TRACE_ID has gen_ai.request.model=smoke-model"
}

# --- otel_collector (no query API: its debug exporter's log is the record)
up_otel_collector() { run collector -p 14321:4318 -v "$HERE/../compose/e2e/collector.yaml:/etc/otelcol/config.yaml:ro" otel/opentelemetry-collector-contrib:0.111.0 --config=/etc/otelcol/config.yaml
  wait_for "collector listening" 30 bash -c 'curl -sS -o /dev/null -X POST http://localhost:14321/v1/traces -H "content-type: application/json" -d "{}"'; }
cfg_otel_collector() { DESTS=(collector); write_config <<EOF
  collector: {preset: otel_collector, url: "http://localhost:14321", allow_private: true}
EOF
}
check_otel_collector() {
  local logs="$TMP/collector.log"
  wait_for "collector logged the services and the gen_ai attributes" 30 bash -c "
    docker logs smoke-$NAME-collector >$logs 2>&1
    grep -q '$SVC-http' $logs && grep -q '$SVC-grpc' $logs && grep -q '$SVC-genai' $logs &&
    grep -q 'gen_ai.request.model' $logs && grep -q 'smoke-model' $logs"
  ASSERTED="collector debug exporter log shows the 3 services and gen_ai.request.model=smoke-model"
}

# --- tempo
up_tempo() { run tempo -p 3200:3200 -p 14322:4318 -v "$HERE/tempo.yaml:/etc/tempo.yaml:ro" grafana/tempo:2.6.1 -config.file=/etc/tempo.yaml
  wait_for "tempo ready" 60 bash -c 'curl -fsS http://localhost:3200/ready | grep -q ready'; }
cfg_tempo() { DESTS=(tempo); write_config <<EOF
  tempo: {preset: tempo, url: "http://localhost:14322", allow_private: true}
EOF
}
check_tempo() {
  wait_for "tempo returns the gen_ai trace by id" 60 bash -c "curl -fsS http://localhost:3200/api/traces/$TRACE_ID | grep -q smoke-model"
  local s
  for s in "$SVC-http" "$SVC-grpc"; do
    wait_for "tempo search finds $s" 60 bash -c "curl -fsS 'http://localhost:3200/api/search?tags=service.name%3D$s&limit=20' | python3 -c 'import json,sys; sys.exit(0 if len(json.load(sys.stdin).get(\"traces\", [])) >= 3 else 1)'"
  done
  ASSERTED="Tempo API: trace by id has smoke-model; search by service.name finds 3 http and 3 grpc traces"
}

# --- phoenix (read API: GET /v1/projects/<project>/spans)
# phoenix 23.0.0, pinned by digest
up_phoenix() { run phoenix -e PHOENIX_ENABLE_AUTH=false -p 16006:6006 arizephoenix/phoenix@sha256:e45e02e58beb664c52af2f251cd808c5ee5326caa5ee2868fc9bf01e72ae41ed
  wait_for "phoenix healthy" 90 curl -fsS http://localhost:16006/healthz; }
cfg_phoenix() { DESTS=(phoenix); write_config <<EOF
  phoenix: {preset: phoenix, url: "http://localhost:16006", allow_private: true}
EOF
}
check_phoenix() {
  wait_for "phoenix holds the spans" 45 bash -c "
    curl -fsS 'http://localhost:16006/v1/projects/default/spans?limit=200' >$TMP/phoenix.json &&
    python3 -c '
import json, sys
d = json.load(open(\"$TMP/phoenix.json\"))[\"data\"]
ids = {s[\"context\"][\"trace_id\"] for s in d}
sys.exit(0 if \"$TRACE_ID\" in ids and len(d) >= 13 else 1)'"
  ASSERTED="Phoenix REST API /v1/projects/default/spans: 13 spans, including trace $TRACE_ID"
}

# --- clickhouse
CH="curl -fsS http://localhost:18123 --user default:smoke"
up_clickhouse() { run clickhouse -e CLICKHOUSE_USER=default -e CLICKHOUSE_PASSWORD=smoke -p 18123:8123 clickhouse/clickhouse-server:24.8
  wait_for "clickhouse ping" 60 curl -fsS http://localhost:18123/ping
  $CH --data-binary @"$HERE/clickhouse.sql" >/dev/null; }
cfg_clickhouse() { DESTS=(ch); write_config <<EOF
  ch: {kind: clickhouse, url: "http://localhost:18123", table: otel_traces, user: default, password: smoke, allow_private: true}
EOF
}
check_clickhouse() {
  wait_for "clickhouse holds 13 spans of this run" 30 bash -c "[ \"\$($CH --data-binary \"SELECT count() FROM otel_traces WHERE ServiceName LIKE '$SVC-%'\")\" = 13 ]"
  [ "$($CH --data-binary "SELECT SpanAttributes['gen_ai.request.model'] FROM otel_traces WHERE TraceId = '$TRACE_ID'")" = smoke-model ]
  ASSERTED="ClickHouse SELECT: 13 rows for the run's services; the gen_ai row has SpanAttributes['gen_ai.request.model']=smoke-model"
}

# --- elasticsearch and opensearch (one `_bulk` sink kind each)
up_elasticsearch() { run es -e discovery.type=single-node -e xpack.security.enabled=false -e ES_JAVA_OPTS="-Xms512m -Xmx512m" -p 19200:9200 docker.elastic.co/elasticsearch/elasticsearch:8.15.3
  wait_for "elasticsearch green or yellow" 90 bash -c 'curl -fsS "http://localhost:19200/_cluster/health?wait_for_status=yellow&timeout=1s"'; }
up_opensearch() { run os -e discovery.type=single-node -e DISABLE_SECURITY_PLUGIN=true -e DISABLE_INSTALL_DEMO_CONFIG=true -e OPENSEARCH_JAVA_OPTS="-Xms512m -Xmx512m" -p 19200:9200 public.ecr.aws/opensearchproject/opensearch:2.17.1
  wait_for "opensearch green or yellow" 90 bash -c 'curl -fsS "http://localhost:19200/_cluster/health?wait_for_status=yellow&timeout=1s"'; }
cfg_elasticsearch() { DESTS=(es); write_config <<EOF
  es: {kind: elasticsearch, url: "http://localhost:19200", index: "smoke-{date}", allow_private: true}
EOF
}
cfg_opensearch() { DESTS=(os); write_config <<EOF
  os: {kind: opensearch, url: "http://localhost:19200", index: "smoke-{date}", allow_private: true}
EOF
}
check_elasticsearch() {
  curl -fsS -X POST "http://localhost:19200/smoke-*/_refresh" >/dev/null 2>&1 || true
  wait_for "the index holds 13 spans of this run" 30 bash -c "
    curl -fsS -X POST 'http://localhost:19200/smoke-*/_refresh' >/dev/null
    [ \"\$(curl -fsS 'http://localhost:19200/smoke-*/_count?q=%22$SVC-%22' | python3 -c 'import json,sys; print(json.load(sys.stdin)[\"count\"])')\" = 13 ]"
  grep -q smoke-model < <(curl -fsS "http://localhost:19200/smoke-*/_search?q=%22$TRACE_ID%22")
  ASSERTED="_search/_count: 13 documents for the run; the gen_ai document (trace $TRACE_ID) has smoke-model"
}
check_opensearch() { check_elasticsearch; }

# --- kafka (the topic is consumed with the broker's own console consumer, OTLP/JSON values)
up_kafka() { run kafka -p 9092:9092 apache/kafka:3.8.0
  wait_for "kafka broker" 60 docker exec "smoke-$NAME-kafka" /opt/kafka/bin/kafka-topics.sh --bootstrap-server localhost:9092 --list
  docker exec "smoke-$NAME-kafka" /opt/kafka/bin/kafka-topics.sh --bootstrap-server localhost:9092 --create --topic smoke >/dev/null; }
cfg_kafka() { DESTS=(bus); write_config <<EOF
  bus: {kind: kafka, brokers: "localhost:9092", topic: smoke, format: otlp_json, per: span, allow_private: true}
EOF
}
check_kafka() {
  docker exec "smoke-$NAME-kafka" /opt/kafka/bin/kafka-console-consumer.sh --bootstrap-server localhost:9092 \
    --topic smoke --from-beginning --max-messages 13 --timeout-ms 60000 >"$TMP/kafka.out"
  [ "$(wc -l <"$TMP/kafka.out")" -eq 13 ]
  grep -q "$SVC-http" "$TMP/kafka.out"
  grep -q "$SVC-grpc" "$TMP/kafka.out"
  grep -q "$SVC-genai" "$TMP/kafka.out"
  grep -q "$TRACE_ID" "$TMP/kafka.out"
  grep -q smoke-model "$TMP/kafka.out"
  ASSERTED="kafka-console-consumer read 13 records from the topic: the 3 services, and trace $TRACE_ID with smoke-model"
}

# --- nats (a subscriber on the subject tree, started before the spans are sent)
up_nats() { run nats -p 4222:4222 public.ecr.aws/docker/library/nats:2.10.22
  wait_for "nats port" 30 bash -c 'exec 3<>/dev/tcp/127.0.0.1/4222'
  python3 - "$TMP/nats.out" >/dev/null 2>&1 <<'PY' &
import socket, sys, time
s = socket.create_connection(("127.0.0.1", 4222))
s.sendall(b'CONNECT {"verbose":false}\r\nSUB llm.> 1\r\nPING\r\n')
f, end = open(sys.argv[1], "a"), time.time() + 120
buf = b""
s.settimeout(1)
while time.time() < end:
    try:
        buf += s.recv(65536)
    except socket.timeout:
        continue
    while b"\r\n" in buf:
        head, rest = buf.split(b"\r\n", 1)
        if head.startswith(b"MSG "):
            n = int(head.split()[-1])
            if len(rest) < n + 2:
                break
            f.write(head.decode() + " " + rest[:n].hex() + "\n"); f.flush()   # a message is OTLP protobuf
            buf = rest[n + 2:]
        else:
            if head == b"PING": s.sendall(b"PONG\r\n")
            buf = rest
PY
  BG+=($!); sleep 1; }
cfg_nats() { DESTS=(bus); write_config <<EOF
  bus: {kind: nats, servers: "nats://localhost:4222", subject: "llm.{service}.{operation}", allow_private: true}
EOF
}
check_nats() {
  wait_for "the subscriber got 13 messages" 30 bash -c "[ \"\$(wc -l <$TMP/nats.out)\" -ge 13 ]"
  grep -q "^MSG llm.$SVC-genai.chat " "$TMP/nats.out"
  grep -q "^MSG llm.$SVC-http\." "$TMP/nats.out"
  grep -q "^MSG llm.$SVC-grpc\." "$TMP/nats.out"
  # the payload is hex: the trace id as is, and "smoke-model" as hex of its ASCII
  grep -q "$TRACE_ID" "$TMP/nats.out"
  grep -q "$(printf smoke-model | od -An -tx1 | tr -d ' \n')" "$TMP/nats.out"
  ASSERTED="a NATS subscriber on llm.> got 13 messages: subjects llm.{service}.{operation}; the gen_ai payload (OTLP protobuf) holds trace $TRACE_ID and smoke-model"
}

# --- s3 (MinIO, from Chainguard by digest: minio's own registries no longer serve images; bucket made and listed with curl's SigV4)
S3="curl -fsS --user smokeaccess:smokesecret123 --aws-sigv4 aws:amz:us-east-1:s3"
up_s3() { run minio -e MINIO_ROOT_USER=smokeaccess -e MINIO_ROOT_PASSWORD=smokesecret123 -p 19000:9000 --tmpfs /data:uid=65532 \
    cgr.dev/chainguard/minio@sha256:28f164c066f5ed71e8735361910308da83c38782dd239e9a1218f515063a4f9c server /data
  wait_for "minio live" 30 curl -fsS http://localhost:19000/minio/health/live
  $S3 -X PUT http://localhost:19000/smoke >/dev/null; }
cfg_s3() { DESTS=(archive); write_config <<EOF
  archive: {kind: s3, bucket: smoke, endpoint: "http://localhost:19000", region: us-east-1, access_key: smokeaccess, secret_key: smokesecret123, prefix: router, gzip: false, allow_private: true}
EOF
}
s3_fetch() { # every object under router/ into s3.out; true when they hold 13 lines
  local key
  : >"$TMP/s3.out"
  for key in $($S3 'http://localhost:19000/smoke?list-type=2&prefix=router/' | grep -o '<Key>[^<]*' | sed 's/<Key>//'); do
    $S3 "http://localhost:19000/smoke/$key" >>"$TMP/s3.out"
  done
  [ "$(wc -l <"$TMP/s3.out")" -eq 13 ]
}
check_s3() {
  # (the spans arrive in several batches, so several objects: wait until they hold all 13)
  wait_for "the bucket holds 13 spans" 30 s3_fetch
  local keys
  keys=$($S3 'http://localhost:19000/smoke?list-type=2&prefix=router/' | grep -o '<Key>[^<]*' | sed 's/<Key>//')
  grep -q "$TRACE_ID" "$TMP/s3.out"
  grep -q smoke-model "$TMP/s3.out"
  ASSERTED="MinIO (SigV4 list and get): $(echo "$keys" | wc -w) object(s) hold 13 NDJSON spans, incl. trace $TRACE_ID with smoke-model"
}

# --- webhook (a tiny receiver; the HMAC signature is checked too)
up_webhook() { python3 "$HERE/receiver.py" 14400 "$TMP/webhook.out" >/dev/null 2>&1 &
  BG+=($!); sleep 1; }
cfg_webhook() { DESTS=(audit); write_config <<EOF
  audit: {kind: webhook, url: "http://127.0.0.1:14400/ingest", format: canonical, signing_secret: smoke-secret, allow_private: true}
EOF
}
check_webhook() {
  wait_for "the receiver got 13 spans" 30 bash -c "python3 - '$TMP/webhook.out' <<'PY'
import json, sys
n = sum(len(json.loads(json.loads(l)['body'])['spans']) for l in open(sys.argv[1]))
sys.exit(0 if n == 13 else 1)
PY"
  python3 - "$TMP/webhook.out" <<'PY'
import hashlib, hmac, json, sys
for l in open(sys.argv[1]):
    r = json.loads(l)
    t, v1 = (p.split("=", 1)[1] for p in r["signature"].split(","))
    want = hmac.new(b"smoke-secret", f"{t}.{r['body']}".encode(), hashlib.sha256).hexdigest()
    assert hmac.compare_digest(v1, want), "bad signature"
PY
  grep -q "$TRACE_ID" "$TMP/webhook.out"
  grep -q smoke-model "$TMP/webhook.out"
  ASSERTED="webhook receiver got 13 canonical spans with valid X-Router-Signature HMACs; trace $TRACE_ID has smoke-model"
}

# --- stdout and file
up_stdout_file() { :; }
cfg_stdout_file() { DESTS=(out trail); write_config <<EOF
  out: {kind: stdout, format: ndjson}
  trail: {kind: file, path: "$TMP/spans.ndjson"}
EOF
}
check_stdout_file() {
  wait_for "the file holds 13 lines" 30 bash -c "[ \"\$(wc -l <$TMP/spans.ndjson)\" -eq 13 ]"
  grep -q "$TRACE_ID" "$TMP/spans.ndjson"
  grep -q smoke-model "$TMP/spans.ndjson"
  [ "$(grep -c "$TRACE_ID" "$TMP/router.log")" -ge 1 ]
  grep -q "$SVC-grpc" "$TMP/router.log"
  [ "$(stat -c %a "$TMP/spans.ndjson")" = 600 ]
  ASSERTED="file sink: 13 NDJSON lines, mode 0600, trace $TRACE_ID with smoke-model; stdout sink printed the spans"
}

# --- openobserve (no preset: kind otlp with its basic auth; query via its search API)
OO_AUTH="root@example.com:Complexpass#123"
up_openobserve() { run oo -e ZO_ROOT_USER_EMAIL=root@example.com -e "ZO_ROOT_USER_PASSWORD=Complexpass#123" -p 15080:5080 public.ecr.aws/zinclabs/openobserve:v0.14.0
  wait_for "openobserve healthz" 60 curl -fsS http://localhost:15080/healthz; }
cfg_openobserve() { DESTS=(oo); local b; b=$(printf %s "$OO_AUTH" | base64)
  write_config <<EOF
  oo: {kind: otlp, url: "http://localhost:15080/api/default/v1/traces", headers: {authorization: "Basic $b"}, allow_private: true}
EOF
}
check_openobserve() {
  local now q
  now=$(date +%s)
  q="{\"query\":{\"sql\":\"select count(*) as n from \\\"default\\\"\",\"start_time\":$(((now - 3600) * 1000000)),\"end_time\":$(((now + 3600) * 1000000))}}"
  wait_for "openobserve holds 13 spans" 45 bash -c "curl -fsS -u '$OO_AUTH' -X POST 'http://localhost:15080/api/default/_search?type=traces' -H 'content-type: application/json' -d '$q' | python3 -c 'import json,sys; sys.exit(0 if json.load(sys.stdin)[\"hits\"][0][\"n\"] == 13 else 1)'"
  ASSERTED="OpenObserve _search?type=traces: count(*) = 13"
}

# ---------------------------------------------------------------------------------------------
# Tier 2: a vendor's cloud. Skips (and passes) when its secrets are not set. Config is written with
# ${env:NAME} references: no secret is ever put in a file or printed.

# saas_config <names of required secrets...> then the destination YAML on stdin
saas_need() { # NAME... : prints the first one that is not set
  local n
  for n in "$@"; do if [ -z "${!n:-}" ]; then echo "$n"; return 0; fi; done
}
saas() {
  local missing
  case "$NAME" in
    saas-langfuse) REQ=(LANGFUSE_PUBLIC_KEY LANGFUSE_SECRET_KEY) ;;
    saas-braintrust) REQ=(BRAINTRUST_API_KEY BRAINTRUST_PROJECT_ID) ;;
    saas-langsmith) REQ=(LANGSMITH_API_KEY) ;;
    saas-datadog) REQ=(DD_API_KEY) ;;
    saas-honeycomb) REQ=(HONEYCOMB_API_KEY) ;;
    saas-grafana_cloud) REQ=(GRAFANA_CLOUD_ZONE GRAFANA_CLOUD_INSTANCE_ID GRAFANA_CLOUD_API_KEY) ;;
    saas-new_relic) REQ=(NEW_RELIC_LICENSE_KEY) ;;
    saas-logfire) REQ=(LOGFIRE_WRITE_TOKEN) ;;
    saas-opik) REQ=(OPIK_API_KEY) ;;
    saas-arize_ax) REQ=(ARIZE_SPACE_ID ARIZE_API_KEY) ;;
    saas-datadog_traces) REQ=(DD_API_KEY) ;;
    saas-weave) REQ=(WANDB_API_KEY) ;;
    saas-mlflow) REQ=(MLFLOW_URL MLFLOW_EXPERIMENT_ID) ;;
    saas-traceloop) REQ=(TRACELOOP_API_KEY) ;;
    saas-laminar) REQ=(LAMINAR_API_KEY) ;;
    saas-dynatrace) REQ=(DYNATRACE_ENV_ID DYNATRACE_API_KEY) ;;
    saas-signoz) REQ=(SIGNOZ_INGESTION_KEY) ;;
    saas-clickstack) REQ=(CLICKSTACK_URL CLICKSTACK_API_KEY) ;;
    saas-elastic) REQ=(ELASTIC_URL ELASTIC_API_KEY) ;;
    saas-splunk) REQ=(SPLUNK_REALM SPLUNK_API_KEY) ;;
    saas-axiom) REQ=(AXIOM_API_KEY AXIOM_DATASET) ;;
    saas-langwatch) REQ=(LANGWATCH_API_KEY) ;;
    saas-raindrop) REQ=(RAINDROP_WRITE_KEY) ;;
    saas-sentry) REQ=(SENTRY_ORG_ID SENTRY_PROJECT_ID SENTRY_PUBLIC_KEY) ;;
    *) echo "unknown integration: $NAME" >&2; exit 2 ;;
  esac
  missing=$(saas_need "${REQ[@]}")
  if [ -n "$missing" ]; then
    echo "skipped: $missing not set"
    summary skipped "skipped: $missing not set"
    trap - EXIT
    rm -rf "$TMP"
    exit 0
  fi
  case "$NAME" in
    saas-langfuse) DESTS=(v); write_config <<EOF
  v: {preset: langfuse, region: ${LANGFUSE_REGION:-eu}, public_key: "\${env:LANGFUSE_PUBLIC_KEY}", secret_key: "\${env:LANGFUSE_SECRET_KEY}"}
EOF
      ;;
    saas-braintrust) DESTS=(v); write_config <<EOF
  v: {preset: braintrust, api_key: "\${env:BRAINTRUST_API_KEY}", project_id: "\${env:BRAINTRUST_PROJECT_ID}"}
EOF
      ;;
    saas-langsmith) DESTS=(v); write_config <<EOF
  v: {preset: langsmith, api_key: "\${env:LANGSMITH_API_KEY}"}
EOF
      ;;
    saas-datadog) DESTS=(v); write_config <<EOF
  v: {preset: datadog_llmobs, site: ${DD_SITE:-datadoghq.com}, api_key: "\${env:DD_API_KEY}"}
EOF
      ;;
    saas-honeycomb) DESTS=(v); write_config <<EOF
  v: {preset: honeycomb, region: ${HONEYCOMB_REGION:-us}, api_key: "\${env:HONEYCOMB_API_KEY}"}
EOF
      ;;
    saas-grafana_cloud) DESTS=(v); write_config <<EOF
  v: {preset: grafana_cloud, zone: "\${env:GRAFANA_CLOUD_ZONE}", instance_id: "\${env:GRAFANA_CLOUD_INSTANCE_ID}", api_key: "\${env:GRAFANA_CLOUD_API_KEY}"}
EOF
      ;;
    saas-new_relic) DESTS=(v); write_config <<EOF
  v: {preset: new_relic, region: ${NEW_RELIC_REGION:-us}, api_key: "\${env:NEW_RELIC_LICENSE_KEY}"}
EOF
      ;;
    saas-logfire) DESTS=(v); write_config <<EOF
  v: {preset: logfire, region: ${LOGFIRE_REGION:-us}, api_key: "\${env:LOGFIRE_WRITE_TOKEN}"}
EOF
      ;;
    saas-opik) DESTS=(v); write_config <<EOF
  v: {preset: opik, api_key: "\${env:OPIK_API_KEY}"}
EOF
      ;;
    saas-arize_ax) DESTS=(v); write_config <<EOF
  v: {preset: arize_ax, space_id: "\${env:ARIZE_SPACE_ID}", api_key: "\${env:ARIZE_API_KEY}"}
EOF
      ;;
    saas-datadog_traces) DESTS=(v); write_config <<EOF
  v: {preset: datadog, site: ${DD_SITE:-datadoghq.com}, api_key: "\${env:DD_API_KEY}"}
EOF
      ;;
    saas-weave) DESTS=(v); write_config <<EOF
  v: {preset: weave, api_key: "\${env:WANDB_API_KEY}"}
EOF
      ;;
    saas-mlflow) DESTS=(v); write_config <<EOF
  v: {preset: mlflow, url: "\${env:MLFLOW_URL}", experiment_id: "\${env:MLFLOW_EXPERIMENT_ID}"}
EOF
      ;;
    saas-traceloop) DESTS=(v); write_config <<EOF
  v: {preset: traceloop, api_key: "\${env:TRACELOOP_API_KEY}"}
EOF
      ;;
    saas-laminar) DESTS=(v); write_config <<EOF
  v: {preset: laminar, api_key: "\${env:LAMINAR_API_KEY}"}
EOF
      ;;
    saas-dynatrace) DESTS=(v); write_config <<EOF
  v: {preset: dynatrace, env_id: "\${env:DYNATRACE_ENV_ID}", api_key: "\${env:DYNATRACE_API_KEY}"}
EOF
      ;;
    saas-signoz) DESTS=(v); write_config <<EOF
  v: {preset: signoz, region: ${SIGNOZ_REGION:-us}, api_key: "\${env:SIGNOZ_INGESTION_KEY}"}
EOF
      ;;
    saas-clickstack) DESTS=(v); write_config <<EOF
  v: {preset: clickstack, url: "\${env:CLICKSTACK_URL}", api_key: "\${env:CLICKSTACK_API_KEY}"}
EOF
      ;;
    saas-elastic) DESTS=(v); write_config <<EOF
  v: {preset: elastic, url: "\${env:ELASTIC_URL}", api_key: "\${env:ELASTIC_API_KEY}"}
EOF
      ;;
    saas-splunk) DESTS=(v); write_config <<EOF
  v: {preset: splunk, realm: "\${env:SPLUNK_REALM}", api_key: "\${env:SPLUNK_API_KEY}"}
EOF
      ;;
    saas-axiom) DESTS=(v); write_config <<EOF
  v: {preset: axiom, region: ${AXIOM_REGION:-us-east-1}, api_key: "\${env:AXIOM_API_KEY}", dataset: "\${env:AXIOM_DATASET}"}
EOF
      ;;
    saas-langwatch) DESTS=(v); write_config <<EOF
  v: {preset: langwatch, api_key: "\${env:LANGWATCH_API_KEY}"}
EOF
      ;;
    saas-raindrop) DESTS=(v); write_config <<EOF
  v: {preset: raindrop, api_key: "\${env:RAINDROP_WRITE_KEY}"}
EOF
      ;;
    saas-sentry) DESTS=(v); write_config <<EOF
  v: {preset: sentry, org_id: "\${env:SENTRY_ORG_ID}", project_id: "\${env:SENTRY_PROJECT_ID}", public_key: "\${env:SENTRY_PUBLIC_KEY}"}
EOF
      ;;
  esac
  "$BIN" check --probe --config "$TMP/config.yaml"
  ASSERTED="check --probe: key and path accepted"
  start_router
  send
  assert_delivered
  # Read-back, only where the vendor has a simple read API (Langfuse: its v2 observations).
  if [ "$NAME" = saas-langfuse ]; then
    local host=cloud.langfuse.com
    [ "${LANGFUSE_REGION:-eu}" != us ] || host=us.cloud.langfuse.com
    wait_for "Langfuse returns trace $TRACE_ID" 45 bash -c \
      "curl -fsS -u \"\$LANGFUSE_PUBLIC_KEY:\$LANGFUSE_SECRET_KEY\" 'https://$host/api/public/v2/observations?traceId=$TRACE_ID&fromStartTime=$(date -u -d '-1 hour' +%FT%TZ)' | grep -q $TRACE_ID"
    ASSERTED+="; Langfuse API returned the trace"
  else
    ASSERTED+="; read-back is manual (docs/release.md)"
  fi
  summary PASS "$ASSERTED"
}

# ---------------------------------------------------------------------------------------------
case "$NAME" in
  saas-*) saas ;;
  jaeger | otel_collector | tempo | phoenix | clickhouse | elasticsearch | opensearch | kafka | nats | s3 | webhook | stdout_file | openobserve)
    "up_$NAME"
    "cfg_$NAME"
    start_router
    send
    "check_$NAME"
    assert_delivered
    summary PASS "$ASSERTED"
    ;;
  *) echo "unknown integration: $NAME" >&2; exit 2 ;;
esac
