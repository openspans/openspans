# Operations

Everything an operator needs to run openspans: ports, endpoints, health, metrics, reload,
shutdown, ack modes, auth, the admin API and the CLI. Destinations are in
[destinations.md](destinations.md), routes and transforms in [routing.md](routing.md), and how to
point tools at the router in [sources.md](sources.md). Top-level config keys: `server`, `limits`,
`ingest`, `shutdown`, `destinations`, `transforms`, `routing`; an unknown key is refused at load.

## Ports

| Config key | Default | What |
|---|---|---|
| `server.otlp_http` | `0.0.0.0:4318` | `POST /v1/traces`, `POST /v1/logs`, `POST /ingest/{format}` |
| `server.otlp_grpc` | `0.0.0.0:4317` | OTLP/gRPC (h2c): `TraceService/Export`, `LogsService/Export` |
| `server.admin` | `0.0.0.0:8888` | `/healthz`, `/readyz`, `/v1/admin/*`, `/v1/debug/route` |
| `server.metrics` | `0.0.0.0:9464` | `/metrics` (Prometheus) |

Listeners, `limits.max_connections` and `limits.max_request_bytes` are read at start: a reload that
changes them is refused (the running config stays). Destinations, routes, transforms, auth,
`passthrough_headers`, `ingest.json_logs`, `ack`, `shutdown.*` and `limits.memory_bytes` are applied
on reload. An unchanged destination keeps its queue, breaker, connection and metrics; a changed or
removed one drains what it holds (up to `shutdown.drain`). Config files are read and parsed off the
async runtime.

## Receivers

- **OTLP/HTTP** `/v1/traces`, `/v1/logs`: protobuf or JSON, `Content-Encoding` of gzip, deflate, br,
  zstd or snappy. OTLP/JSON is checked by a streaming pre-pass for depth, values and decoded size
  before its tree is built, and the decoded size is charged to `limits.memory_bytes`. Answers are OTLP's: 200 (with `partialSuccess` for spans of a bad id), 400 for bad
  data (not retried), 413 past `limits.max_request_bytes` (as sent and inflated), 415, and 429 with
  `Retry-After` when the queues hold `limits.memory_bytes`.
- **OTLP/gRPC**: unary Export, `grpc-encoding` gzip and the others above. Answers: `OK`,
  `INVALID_ARGUMENT`, `UNIMPLEMENTED` (metrics), `RESOURCE_EXHAUSTED` (memory cap),
  `UNAVAILABLE` (`ack: delivered` not met), `UNAUTHENTICATED`, `PERMISSION_DENIED`.
- **Gateway JSON logs**: `POST /ingest/{format}` with a JSON object or an array of them. Formats:
  `litellm` (the `generic_api` callback's `StandardLoggingPayload`), `kong` (`ai-proxy` payload logs
  through `http-log`), `openrouter` (Broadcast's webhook, which is OTLP JSON), `untrace`
  (`TracePayload`) and `generic` (your own field map). Each record becomes one GenAI span
  (`gen_ai.operation.name`, `gen_ai.provider.name`, `gen_ai.request.model`, `gen_ai.response.model`,
  `gen_ai.usage.input_tokens`, `gen_ai.usage.output_tokens`, `gen_ai.input.messages`,
  `gen_ai.output.messages`, `error.type`). A record with an id gets the same trace and span id each
  time (a retried webhook lands on the same span); one without gets random ids.

```yaml
ingest:
  json_logs:
    generic:                       # POST /ingest/generic
      fields:                      # target: dotted path in the record
        id: request_id
        timestamp: when            # RFC 3339, or epoch s / ms / µs / ns
        duration_ms: took_ms
        provider: llm.vendor
        request_model: llm.model
        input_tokens: llm.usage.in
        output_tokens: llm.usage.out
        input: prompt
        output: completion
        error: err
        team: team                 # any other name becomes a span attribute
```

Targets: `id`, `trace_id`, `timestamp`, `end_timestamp`, `duration_ms`, `operation`, `provider`,
`request_model`, `response_model`, `input_tokens`, `output_tokens`, `input`, `output`, `error`,
`service`.

### OTLP passthrough fast path

When an OTLP/HTTP or OTLP/gRPC request's spans all go to a destination whose pipeline is the
identity (same encoding: protobuf or JSON; no transform, no mapping, no filter; batch limits and
the body limit allow the whole request), the router forwards the request's original bytes as one
request. The router still decodes the request to route and account its spans, but does not
re-encode them for that destination. That preserves the request's resource and scope grouping and
keeps requests from different exporters separate. A request that the router changes (tenant or
environment from the ingest key, `x-router-attr-*`, reserved `router.*` attributes scrubbed) or
that is transformed, mapped, filtered, split over `batch` or `max_body` or encoded differently is
rewritten per destination as usual.

### Logs to destinations

OTLP log records (`/v1/logs`, HTTP or gRPC) go only to destinations that opt in:

```yaml
destinations:
  collector:
    url: https://collector.example.com/v1/traces
    logs: true                      # logs go to …/v1/logs
    # logs_url: https://other.example.com/v1/logs   # when the url does not end in /v1/traces
```

Log records are routed by the same rules as spans (`when`, `mode`, `default`, budget,
`transforms`; tenant and environment come from the authenticated key). `sample` applies to spans
only: a log that matches a route goes to that route's log destinations whatever its `sample` says,
and logs never advance a reservoir or adaptive sampler. In `when`, a log has its attributes, the
resource's, tenant and environment; status, duration and `gen_ai` fields see their defaults. A destination's transforms
apply to its log records (attributes, body, content drop and PII patterns included). Logs are not
queued (a send per request, at most 8 in flight per destination; past that they are dropped and
counted), their bytes are charged to `limits.memory_bytes` until the sends finish, and destinations
honour `encoding` and `max_body`. Each log piece uses the same `retry.max_elapsed` check as
spans. Reloading a destination under the same name preserves its in-flight log limit; one removed in
one reload and added back in a later one gets a fresh limit.
Log sends are awaited at shutdown (within `shutdown.drain`). Count them with
`router_logs_total{destination,outcome}`; records no matching route sends to a
`logs: true` destination are `destination="none",outcome="unrouted"`. `/v1/metrics` is not received.

- `redact.content: drop` blanks the body of every log record on that destination, and keeps of its
  attributes what it keeps of a span's ([Transforms](routing.md#transforms)).
- `encrypt` covers log attributes only, not the body.
- `logs: true` is refused at load on a destination that is not OTLP (`kind: webhook`, `kafka`,
  `file` and the others answered 501 for every batch).
- A request answered 429 counts nothing and spends no daily budget: its records come again from
  the client. The stateful samplers (`reservoir`, `adaptive`) are not rolled back, so they may see
  the retried spans again; the decision they remembered for a trace is the same on the retry.
- An export bigger than a whole empty `block` queue it is routed to can never be taken: it is
  answered 413 (no `Retry-After`; gRPC INVALID_ARGUMENT), not 429, and counted `dropped_overflow`
  for the destinations it was too large for, with nothing else counted.

## Auth and tenancy

```yaml
ingest:
  auth:
    mode: header                   # none | bearer | header
    header: x-router-key           # for mode: header (the default)
    keys:
      "${secret:acme_key}":        # the key; reference it, never write it
        tenant: acme
        environment: prod          # deployment.environment; the key's wins over the payload's
        rate_limit: { per_second: 100 }
        allowed_cidrs: [10.0.0.0/8, 2001:db8::/32]
  passthrough_headers: [authorization]   # sent on to every destination with that request's spans
```

- `bearer` reads `Authorization: Bearer <key>` (gRPC: the `authorization` metadata); `header` reads
  the named header. No key or an unknown key: 401 (`UNAUTHENTICATED`). A known key from outside its
  `allowed_cidrs`: 403 (`PERMISSION_DENIED`). Over its rate: 429 with `Retry-After: 1`
  (`RESOURCE_EXHAUSTED`). The address is the connection's peer; behind a proxy, put the CIDR check
  on the proxy.
- `passthrough_headers` cannot hold the header auth reads (`authorization` under `bearer`, `header`
  under `header`): it would send the router's own key to every destination, so the config is
  refused. To pass an exporter's `Authorization` on, read the router's key with `mode: header`,
  as above.
- `router.*` is server-owned: client attributes with that prefix are removed, and `router.tenant` is
  always the authenticated key's tenant. The key's `environment` becomes `deployment.environment`
  and wins over the payload's (a payload environment is kept only when the key has none).
  `router_received_spans_total` is labelled with the tenant.
- A request header `x-router-attr-<name>: value` becomes the span attribute `<name>` (at most 16 per
  request, 256 bytes each, not overwriting the span's own). `router.*`, `deployment.environment`
  and `deployment.environment.name` cannot be set this way.
- Keys are compared in constant time across the configured entries. Substituted secrets shorter
  than 4 bytes are not scrubbed from config load errors (too short to replace without eating the
  message); use secrets of at least 4 characters.
- `passthrough_headers` lets the exporter hold the vendor's key: its `Authorization` goes with its
  spans to every destination. Spans of different exporters in one batch are sent in requests of
  their own. A header a destination's config sets is replaced by the request's. The header auth
  reads its key from (`authorization` for `bearer`, the configured `header` otherwise) cannot be
  passed through: that would send the router's own ingest key to every destination.

### `OPENSPANS_KEY`

One ingest key, or a comma-separated list, from the environment. The quick start needs it, the
one-click deploys generate it, and it works with a config file too:

- Each key joins `ingest.auth.keys` as tenant `default`. A key the file names keeps the file's
  settings.
- Where `ingest.auth.mode` is `none` (the default), it becomes `bearer`. With `header`, the keys
  are read from that header. A file that passes `authorization` through then fails to load,
  as it would under `bearer` (see above): use `mode: header` to keep that passthrough.
- So setting it never leaves ingest open: it only adds keys and turns auth on. A value that holds
  no key, or a key under 16 characters, stops the router at start (exit 2).
- It is read at start and on each reload, from the process's environment (which a reload does not
  change). `/v1/admin/config` shows the file, not these keys.

Send with it:

```bash
export OTEL_EXPORTER_OTLP_HEADERS="authorization=Bearer%20$OPENSPANS_KEY"
curl -i -H "authorization: Bearer $OPENSPANS_KEY" -H 'content-type: application/json' \
  -d '{"resourceSpans":[]}' https://router.example.com/v1/traces    # 200; without the key, 401
```

`OTEL_EXPORTER_OTLP_HEADERS` is percent-decoded, and some SDKs turn `+` into a space: write the
space as `%20`, and percent-encode a key that holds `+`, `/` or `=`. The base64 keys Render and
Cloud Run generate can; a key from `openssl rand -hex 32` never does.

### NetworkPolicy

The shipped NetworkPolicy (`deploy/k8s/networkpolicy.yaml`, and the chart with
`networkPolicy.enabled`) opens ingest (4317, 4318) to everyone, limits egress to DNS and the TCP
ports in `networkPolicy.egressPorts` (443), and gives the other two ports to the pods of its own
namespace only. Peers from elsewhere are added per port, by two independent lists of `from` peers:

| Value | Reaches | For |
|---|---|---|
| `networkPolicy.metricsFrom` | 9464 (metrics) only | A Prometheus in another namespace, e.g. `[{namespaceSelector: {matchLabels: {kubernetes.io/metadata.name: monitoring}}}]` |
| `networkPolicy.adminFrom` | 8888 (admin) only, default `[]` | Remote administration: `/v1/admin/*` (config, reload), `/healthz`, `/readyz` |

A scraper in `metricsFrom` cannot call the admin API; naming it in `adminFrom` too is a deliberate
step. Kubelet probes (`/healthz`, `/readyz` on 8888) come from the node, which Calico, Cilium,
kindnet and the cloud CNIs allow. If yours drops them (pods never become Ready), add the node CIDR
to `adminFrom` (`[{ipBlock: {cidr: 10.0.0.0/16}}]`). CI enforces this on kind
(`deploy/helm/kind-policy-test.sh`). In-cluster destinations: `networkPolicy.allowInCluster: true`,
or `networkPolicy.extraEgress`, a list of egress rules appended as given. In `deploy/k8s` edit the
commented examples.

### Helm image

The chart runs `image.repository:image.tag` (the chart's `appVersion` when `tag` is empty). To pin
the image by content, set `image.digest` (`sha256:...`, from
`docker buildx imagetools inspect ghcr.io/openspans/openspans:X.Y.Z`): the chart then renders
`repository@digest` and ignores `image.tag`, since the registry resolves a digest alone. Leave it
empty for a tag-based install.

## Ack modes

```yaml
ingest:
  ack: { mode: delivered, timeout: 5s }    # default: { mode: received, timeout: 5s }
destinations:
  langfuse: { preset: langfuse, required: true, ... }
```

| Mode | 200 when | If not |
|---|---|---|
| `received` | decoded and queued | n/a (a full router answers 429) |
| `delivered` | every `required: true` destination answered 2xx for the request's spans | 503 with `Retry-After: 1` (gRPC `UNAVAILABLE`), at once if a required destination dropped a span (4xx, retries spent, queue full), else at `ack.timeout` |

`delivered` waits only for the spans routed to a `required` destination. A span that is
filtered, sampled out or mapped away for it does not hold the answer. Best-effort destinations
are not waited for. A 503 after the timeout does not cancel what is queued: the exporter's
retry may deliver a span again to a destination that already has it (most backends upsert by
span id). `delivered` needs at least one `required` destination. The
request waits up to the slowest required destination's retries: keep `retry.max_attempts`
and `retry.timeout` of a required destination small enough for `ack.timeout`.

For downstream OTLP replies up to 64 KiB, a positive partial-success rejection count
increments `rejected` for that destination. Only the remainder counts as delivered. A
warning with zero rejections is successful. Empty, oversized or unparseable replies use HTTP
status alone. The router never retries a 2xx partial rejection. OTLP does not identify which
records failed, so every delivered-mode request with required spans in that piece fails
(503 or gRPC UNAVAILABLE). An exporter retry can duplicate already accepted spans. Log
ingest stays asynchronous.

`failover` and `dead_letter` and the ack: when a required destination drops a span and its
`dead_letter` takes a copy, the request is still answered 503 (the required destination did not
take it); the copy carries no ack and is for the operator. When a `failover` takes the span of a
required destination whose breaker is open, the failover's answer decides: a 2xx there counts as
delivered (200), a drop there fails the request.

## Health

- `GET /healthz`: 200 while the process runs.
- `GET /readyz`: 200 while the router takes traffic; 503 when the queues hold more than 90% of
  `limits.memory_bytes`, and once a stop has begun. A config that fails to load at start stops
  the process with exit code 2 (and says why on stderr). A reload that fails keeps the running
  config, so the router stays ready: see `router_config_reloads_total{result="error"}` and the log.

## Metrics

On `server.metrics` at `/metrics`. Labels are bounded (receivers, tenants, destination names,
outcomes); never a trace id, a conversation or a secret.

| Metric | Meaning |
|---|---|
| `router_received_spans_total{receiver,tenant}` | Spans accepted. `receiver` is `otlp_http`, `otlp_grpc` or `json_logs`; `tenant` is `default` without auth. |
| `router_received_logs_total{receiver,tenant}` | Log records accepted. |
| `router_spans_total{destination,outcome}` | Where each span a route names ends: `delivered`, `rejected`, `sampled_out`, `filtered`, `dropped_overflow`, `dropped_4xx`, `dropped_retries`, `dropped_shutdown`, or `dead_lettered` / `failed_over` when a `dead_letter` or `failover` took it (the other destination counts it again as its own). |
| `router_spans_unrouted_total` | Spans no route (and no default) sent anywhere. |
| `router_logs_total{destination,outcome}` | Log records by `delivered`, `rejected`, `sampled_out`, `filtered`, `dropped_overflow`, `dropped_4xx`, `dropped_retries`, `dropped_shutdown`, or `unrouted` (`destination="none"`). |
| `router_requests_total{destination,code}` | Sends by class of answer: `1xx`, `2xx`, `3xx`, `4xx`, `429`, `5xx`, `none`. |
| `router_queue_bytes{destination}` | Bytes queued for a destination. |
| `router_breaker_state{destination}` | A destination's circuit breaker: 0 closed, 1 open, 2 half-open. |
| `router_send_seconds{destination}` | Histogram: how long each send to a destination took. |
| `router_split_requests_total{destination}` | Extra requests made by splitting a batch over the destination's `max_body`. |
| `router_ingest_to_send_seconds` | Histogram, per span: receipt to the destination's 2xx. Read the P95 here. |
| `router_config_reloads_total{result}` | Reloads, `ok` or `error`. |

## Reload

The config is re-read on `SIGHUP` and whenever the file changes (its modification time or size,
checked every 2 s; a Kubernetes ConfigMap's symlink swap counts). A config that fails to
load, validate or only changes a start-only field is refused, counted (`result="error"`), logged
with the reason, and the running one stays. Destinations that are removed or changed drain what
they hold first (up to `shutdown.drain`); unchanged ones keep their queue, breaker, connection and
metrics. A destination that names a TLS file (`tls.ca`, `tls.client_cert`, `tls.client_key`) is
rebuilt on every reload, so a rotated file at the same path is re-read. Secrets read from files are
re-read at the same time. The new sinks are built off the runtime, and a `SIGTERM` during a slow
reload is handled at once: the reload is abandoned and the running config is flushed.

## Shutdown

On `SIGTERM` or Ctrl-C: `/readyz` goes 503 but the listeners keep taking requests for
`shutdown.grace` (default 5 s, 0 allowed) so a balancer stops sending. Then they stop taking
connections and let requests finish, and every destination's queue (and every drain a reload
started) is flushed, all under one deadline, `shutdown.drain` (default 20 s). What is left is
counted as `dropped_shutdown` (log records too, in `router_logs_total`). Requests in flight get at
most half of `shutdown.drain`, so a client holding a connection open cannot take the time the
queues need to flush. A request that reaches the router once its queues are closed is refused
(429, gRPC `RESOURCE_EXHAUSTED`) rather than answered 200 and dropped. Set Kubernetes' `terminationGracePeriodSeconds`
above `preStop` plus `shutdown.grace` plus `shutdown.drain` (the shipped manifests use 40 s for
5 s + 5 s + 20 s).

## Limits

Defaults: `limits.memory_bytes` 512MiB, `limits.max_request_bytes` 16MiB, `limits.max_connections` 4096.
`limits.memory_bytes` bounds the queues; request bytes being read are bounded too, by the same
size (or one `max_request_bytes`, if larger). A request that announces more than
`max_request_bytes` is answered 413 at once. Otherwise its `Content-Length` is reserved before the
body is read, and a request that would pass the budget is answered 429 with `Retry-After`. A
request without a `Content-Length` (chunked) reserves 64 KiB and grows the reservation as its
body arrives. A compressed body also counts for what it inflates to: when the room for that is not
there the answer is 429. `limits.max_connections` (default 4096) caps open connections to the
ingest listeners (HTTP and gRPC); past it a new one is closed. Admin and metrics have a cap of
their own (64), so probes work during an ingest connection flood. A client has 10 s to send its
headers and 30 s to send its body. `max_request_bytes` and `max_connections` are read at start;
`memory_bytes` applies on reload too. Decoded protobuf/log record weight is charged to the budget
as well as the wire bytes: protobuf decode growth is charged after decoding, so it is accounted but
not prevented.

**What a JSON body costs.** OTLP/JSON is scanned before `serde_json` builds its tree, and the
tree's size is estimated from what `serde_json::Value` takes on a 64-bit target: 32 bytes a node,
text rounded up to 8, a 768-byte first leaf and 160 bytes a member for an object, 96 bytes a slot
for an array (its `Vec` doubles). That estimate, plus the body itself, is charged to the in-flight
budget before the tree is built; a request the budget cannot hold is answered 429. A JSON body can
cost up to about 140 times its wire size (a body of one-member objects is the worst shape measured); a
typical OTLP body costs far less. `crates/otlp/tests/json_estimate.rs` measures the peak
allocation of adversarial shapes against the estimate. Protobuf bodies are charged for their
bytes as read and again after decoding.

## Admin API

On `server.admin`. `/healthz` and `/readyz` always answer. Off loopback without
`server.admin_token`, every `/v1/admin/*` and `/v1/debug/*` request is refused with 403 (the router
warns at start); on loopback without a token they answer for local use. With `server.admin_token`
set, those endpoints need `Authorization: Bearer <token>`. Nothing here changes the router.

| Request | Answer |
|---|---|
| `GET /v1/admin/destinations` | Each destination: `name`, `kind`, `url` (no credentials, no query), `required`, `logs`, `queue_bytes`, `breaker` (null: there is none yet), `last_success_unix`, `last_error`, `spans` (counts by outcome). |
| `GET /v1/admin/config` | The config as written, with references (`${secret:x}`) kept and anything that looks like a credential, written in place, as `<redacted>`. Redaction is heuristic (sensitive field names, headers, URL userinfo and long/mixed path segments); a token in a short path segment or an unusual field name can still show. |
| `POST /v1/debug/route` | Body: an OTLP/JSON trace export. For each span: `routes` (names matched), `unrouted`, `sampled_out`, `filtered` (a spent budget, or the destination's `map` dropped it), and `destinations` with the span as that destination would get it, transforms and `map` applied (OTLP JSON). Nothing is sent. |
| `POST /v1/admin/destinations/{name}/probe` | Sends an empty export to the destination: `{"destination": "name", "status": 200, "latency_ms": 41}` (`status` null: no answer). 404 for an unknown name. |

## CLI

```
openspans run [--config FILE]          # or OPENSPANS_CONFIG; default /etc/openspans/config.yaml
openspans check [--config FILE] [--probe]
openspans test [--config FILE] SPAN.json   # offline route test, the same answer as /v1/debug/route
openspans doctor [--config FILE] [TRACE]  # what your agent sends
openspans presets
openspans version
```

- `check` validates the file (exit 0, else 2 with the reason). `--probe` also sends each
  destination an empty export and prints its answer; it fails when a destination does not answer
  or answers 401, 403, 404 or 5xx.
- `test` reads an OTLP/JSON trace export (`-` for stdin) and prints, as JSON, the routes it matches
  and what each destination would receive.
- `doctor` reports what a set of spans holds: model and tool calls, tokens, cost, the fields
  `content: drop` would remove and where the built-in PII patterns match. It prints names and
  counts, never a value (names are checked against the same patterns). With `--config` it adds
  what each destination would get, routes that matched nothing and spans no route takes; nothing
  is sent. `TRACE` is an OTLP/JSON trace export (`-` for stdin). Without it, `doctor` receives
  OTLP on `127.0.0.1:4318` and `:4317` until Ctrl-C, keeps at most 10,000 spans (256 MiB) in
  memory and writes nothing to disk. It listens on loopback only, so run the binary on the
  agent's machine (a container's published port does not reach it).
- **Quick start without a file**: when no config is given and `OPENSPANS_DESTINATIONS` is set,
  as `name=url,name=url`, the router sends everything to those OTLP/HTTP endpoints (a base such as
  `http://jaeger:4318` gets `/v1/traces`). It lets in only requests with
  [`OPENSPANS_KEY`](#openspans_key), and refuses to start without one: it listens on every
  interface, and inside a container it cannot tell a laptop from the internet, so an open quick
  start would relay anyone's spans to your destinations. For open ingest, write a file (auth is
  off by default there).

  ```bash
  OPENSPANS_KEY=$(openssl rand -hex 32) \
  OPENSPANS_DESTINATIONS=jaeger=http://jaeger:4318,collector=http://otel:4318 openspans run
  ```

  This config is not reloaded. Use a file for anything beyond a first try.

## One-click deploys

[`render.yaml`](../render.yaml) (Render) and [`deploy/cloudrun/app.json`](../deploy/cloudrun/app.json)
(Cloud Run) run the quick start from the released image (pinned; `scripts/release.sh set-version`
moves the pin). Each asks for `OPENSPANS_DESTINATIONS` and generates `OPENSPANS_KEY`.

- **The key** is under the service's environment: Render's *Environment* tab, or Cloud Run's
  *Variables & Secrets* (`gcloud run services describe openspans --format=yaml`).
- **OTLP/HTTP only.** Both platforms serve one port, HTTPS on 443, routed to `4318`. Point
  exporters at `https://<service URL>` with `OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf`. gRPC,
  admin and metrics are not reachable from outside.
- **Memory.** The queues may hold `limits.memory_bytes` (512MiB by default) when a destination is
  down: Cloud Run gets 1GiB. Render's starter instance has 512MB, so a long outage there restarts
  the router (what it held is lost, as with any restart). Use a file and a smaller
  `limits.memory_bytes`, or a larger instance, to keep the router's own overflow policy.
- **Cloud Run** builds nothing: the button pulls the pinned image from `ghcr.io` and pushes it to
  your project's Artifact Registry, because Cloud Run does not pull from `ghcr.io`. The service
  allows unauthenticated calls, because exporters do not send Google ID tokens: the key is the
  gate.
