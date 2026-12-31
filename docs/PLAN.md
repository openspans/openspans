# openspans: plan

**Status: phases 0 to 2 are built; phase 3 is partly built. 1.0.0 is released.** Written 2026-12-16.
Not built yet: `trace_scope: trace` and tail sampling, the recording proxy receiver, `/v1/metrics`,
usage from harnesses that report it in log records or metrics (Codex CLI, Gemini CLI, Pi),
the native-API sinks except `posthog`, the other transports (Pub/Sub, Kinesis, SQS, Event Hubs,
GCS, Azure Blob, BigQuery), the APISIX JSON-log converter, OTLP/gRPC egress, self-traces and fuzz
targets.
What exists is described in [README](../README.md) and the
pages next to this one.

A stateless router for LLM and agent traces. It takes OpenTelemetry (and the other shapes agent
tools emit) once, and delivers each span to every observability tool a team uses, transformed
for each, as soon as it arrives. It has no database, no disk queue and no backend. It ships as one
binary and one container image, configured by one file. It is what untrace.dev offered, minus the
SaaS: a router you run yourself, beside your agents or in your cluster.

What it brings over from our own code:

- **OTLP ingest** from darkfiber `crates/otlp`, plus the protobuf encoder added in
  aperiodic-io/darkfiber#979.
- **The router's stateless half** from darkfiber `crates/router` in aperiodic-io/darkfiber#979:
  config, match, sampling, redaction, the OTLP/HTTP sink, retry, the SSRF guard, secrets and
  metrics.
- **gRPC ingest, encodings, body splitting and the integration catalogue** from deltapack (its HTTP plumbing and docs only; its compaction codec, DPK1/DPD1, is left out entirely for now):
  `cli/src/grpc.rs`, `cli/src/main.rs` and `docs/integrations.md`.

---

## 1. What we are building, and what we are not

| In | Out |
|---|---|
| Real-time fan-out of each span to N destinations | Storing spans anywhere (no DB, no disk queue, no replay) |
| Per-destination routing rules, sampling, redaction and schema mapping | A trace UI, search, evals or dashboards (the destinations are that) |
| 25+ destinations at launch: OTLP presets, native APIs and transports | A SaaS control plane (OpenSpans Cloud is a separate product, §11 D9) |
| OTLP/HTTP, OTLP/gRPC, gateway JSON logs, an optional recording proxy | Durable at-least-once delivery across restarts (that is darkfiber's router, §2.3) |
| One binary, Docker, Compose, Kubernetes (manifests and a Helm chart) | Anything that needs a backend service to run |

**The delivery contract, stated plainly.** Spans live only in memory, between the request that
brought them and the destination's 2xx. Each destination has a bounded queue. A process killed
with spans queued loses them. A destination down longer than its queue holds loses the overflow.
Both cases are counted in `/metrics` and never silent. Two ack modes let an operator choose where
the risk sits (§4.6):

- **`ack: received`** (default): 200 once the spans are queued.
- **`ack: delivered`**: 200 only once every `required` destination has taken them, so the
  exporter's own retry becomes the durability. This gives at-least-once without a disk.

---

## 2. What we start from

### 2.1 Untrace's feature set (the bar)

From darkfiber `docs/TRACE-ROUTER.md` §1, researched 2026-12-15. Untrace was acquired by
OpenRouter and is now OpenRouter Broadcast. Its SDK and API are deprecated.

| Untrace feature | Here |
|---|---|
| OpenAI-compatible proxy (`X-Untrace-Key`), TS SDK on OTel, Python client, `POST /api/v1/traces` | OTLP/HTTP and gRPC (any OTel SDK, which covers their SDKs), the gateway JSON sink, an optional recording proxy (§4.1). No SDK of our own |
| Ordered YAML rules, first match wins; conditions on model (wildcards), environment, cost, error, latency, tags; AND/OR | The same, plus `all`-match mode, regex, numeric compare, `not`, resource and span attributes, operation and service (§5.2) |
| Sampling: rate per rule, adaptive, reservoir per hour | All three, plus deterministic by `trace_id` or by `session` across instances; optional in-memory tail sampling (§5.3) |
| Fan-out to a list of destinations in parallel | Yes: one queue and one sender per destination; a slow one never blocks another |
| `redact`, `include_only`; PII detection (email, phone, SSN, card, IP) with hash, mask or remove | Yes, applied to span attributes **and** span-event bodies; keyed HMAC hash; content drop; truncate (§5.4) |
| No schema mapping per destination | Mapping per destination: GenAI semconv versions, OpenInference, Langfuse, Datadog LLM Obs and native APIs (§5.5) |
| `retry_attempts: 3`, `timeout_ms: 5000`, global | Per destination: batch, timeout, retry with backoff and jitter, `Retry-After`, circuit breaker, failover, body-size splitting (§4.5) |
| Credentials per destination in a dashboard | `${env:…}`, `${file:…}`, `${secret:…}` references; never inline, never logged (§6.3) |
| Dashboard: trace flow, destination health, costs, route testing | `/metrics`, a read-only admin API (health, last error, breaker state), `openspans test` and `POST /v1/debug/route` for route testing, and cost enrichment (§7) |
| Destinations: LangSmith, Langfuse, Keywords AI, Helicone, Phoenix, LangWatch, webhooks | 25+ at launch, 35+ planned (§8) |

**Details from untrace's docs and OpenRouter Broadcast (read 2026-12-16), and where each lands:**

| Seen there | Here |
|---|---|
| Condition keys `model` (glob), `environment`, `cost: "> 0.10"`, `latency_ms`, `error: true \| {code: 429} \| {type: timeout}`, `tags.<k>`, `endpoint`, `condition: true` (catch-all); `AND`/`OR`, no `NOT` | All of them as fields of §5.2 (`genai.request_model`, `resource.deployment.environment`, `genai.cost_usd`, `duration_ms`, `error`/`error.code`/`error.type`, `tags.*` read from `untrace.tags.*`, `langfuse.tags` and baggage), plus `not`. An `untrace` config importer (`openspans import-untrace rules.yaml`) is cheap: phase 2 |
| `transform: { redact: [fields], include_only: [fields] }` | `redact.attributes`, `include_only` (§5.4) |
| PII `redactionMethod: hash \| mask \| remove`, `customPatterns: [{name, pattern}]`, `allowlist: [regex]` | Same three methods; named custom patterns; an `allow` list of regexes that are never redacted |
| `fieldEncryption` (AES-256-GCM on named fields) | `encrypt` transform: AES-256-GCM per field with a key reference, for destinations a tenant does not trust with clear content (phase 2) |
| A/B split: `sampling: { rate, group: A\|B }` per destination | `sample: { rate, salt }`: two destinations with complementary ranges of the same hash get disjoint halves (phase 2) |
| Reservoir `min/max_traces_per_hour`, `target_cost` per day | `reservoir` and `adaptive` (§5.3); `budget: { cost_usd_per_day }` stops a route sending once its day's enriched cost passes it (phase 2, in memory, per replica) |
| Rate limits per key; `allowedIPs`; keys per environment (`utr_prod_…`) | Ingest keys carry `tenant`, `environment` (stamped on spans), `rate_limit` and `allowed_cidrs` (§4.1) |
| Broadcast: per-destination include/exclude by API key; Privacy Mode (keeps tokens, cost, timing, model); `include_user_email` off by default | Route conditions on `ingest.key`; `redact.content: drop` is Privacy Mode; a `user_identity: drop` switch (drops `user.*`, `enduser.*`) on by default for third-party presets |
| Broadcast: trace metadata via `x-openrouter-trace-*` headers or a `trace` body object | `json_logs` receiver for OpenRouter; also `x-router-attr-<k>` request headers stamped on every span of a request (phase 2) |
| Broadcast: "Test Connection" sends an empty OTLP payload with `X-Test-Connection: true` before save | `openspans check --probe` and `POST /v1/admin/destinations/{name}/probe`: an empty export per destination, answering with status and latency |
| Broadcast webhook: `Method` POST or PUT, headers, mTLS | `webhook.method`, `tls: { client_cert, client_key, ca }` on every HTTP sink |
| Broadcast S3: provider (AWS, R2, GCS, S3-compatible), IAM role, `Path Template` (`{date}`, `{year}`…) | `s3` sink: `endpoint`, static keys or the pod's IAM role (IRSA / workload identity), `path: "traces/{tenant}/{date}/{hour}/{batch_id}.json"` |
| Broadcast destinations beyond §8's list: ClickHouse, BigQuery, Hugging Face Storage Buckets, PostHog, Raindrop, Ramp, Sentry, Snowflake, Vantage, Metronome | ClickHouse, BigQuery, PostHog and Sentry are in §8. Snowflake (Snowpipe Streaming) and Hugging Face buckets (S3-compatible: a preset of `s3`) are phase 3. Raindrop takes OTLP/HTTP traces (checked 16 Dec 2026): the `raindrop` preset, §8 A. Ramp, Vantage and Metronome (cost and billing tools) need their APIs checked before they are planned |
| Dashboard alerts on cost, latency and errors; Slack and PagerDuty | No dashboard. A route with `when: { genai.cost_usd: { gt: … } }` to a `slack` or `pagerduty` webhook preset is the alert, plus Prometheus alert rules shipped with the Helm chart |
| Retention, GDPR delete, HIPAA mode | Not applicable: nothing is stored here. Deletes are each destination's own (as darkfiber D9) |

### 2.2 What exists in our repositories

| Piece | Where | What we take | Change needed |
|---|---|---|---|
| OTLP decode (protobuf and JSON), bounds (`MAX_SPANS`, `MAX_VALUES`, `MAX_DEPTH`, `MAX_EVENTS`), GenAI typed fields, `Content` extraction (messages from attributes **and** events) | darkfiber `crates/otlp/src/lib.rs` (main) | The `Span`/`Log`/`Value` model, `decode_protobuf`, `decode_json`, `gunzip`, `stream_of`'s conversation-id rule (`gen_ai.conversation.id`, else `session.id`) | Cut the `leader0-gateway`/`leader0-node` deps: keep the pure functions and drop the `Adapter`, `Seen` and `Storing` parts |
| OTLP protobuf **encode** (`encode_spans`, round-trip property tests) | darkfiber#979 `crates/otlp` | As is: re-encoding after a transform | — |
| Route config, `match`, `kept` (head sampling on the trace id's random low 8 bytes), redact `Plan` (strictest of routes), `apply` (content drop, attribute drop, regex mask or HMAC hash), `check` | darkfiber#979 `crates/router/src/transform.rs` | Almost all, with its props tests | Extend the matcher (§5.2); per-destination plans become per-destination pipelines |
| OTLP/HTTP sink: `Destination`, `Batch`, `Retry`, `step` (answer → retry/dead/done), `backoff`, `Idempotency-Key`, SSRF (`addr_allowed`, `url_allowed`, resolver `Guard` incl. NAT64/6to4, `no_proxy`), `${secret:}` parsing, `Metrics` and `serve_metrics` | darkfiber#979 `crates/router/src/lib.rs` | All of these | Drop `Lease`, reader groups, route and dead streams and `Worker`'s commit loop. Replace them with an in-memory queue (§4.4). "Dead letter" becomes a counted drop, optionally to a dead-letter *sink* |
| OTLP/gRPC unary Export over h2c, gRPC ↔ HTTP status mapping (429 and 502–504 → `UNAVAILABLE`), `/v1/metrics` path mapping | deltapack `cli/src/grpc.rs` | As is | — |
| Content-encoding decode: gzip, deflate, br, zstd, snappy, gRPC `grpc-encoding`, bounded inflate | deltapack `cli/src/main.rs` (`decoded`, `decompress`, `bounded`, `unzstd`) | As is | — |
| Forward with headers passed through, hop-by-hop stripped, **body split to fit a backend's limit** (`--forward-max-body`) | deltapack `cli/src/main.rs` (`forward`, `forward_pieces`, `strip_hop_by_hop`) | Pass-through mode (§4.3) and splitting for New Relic (1 MB) and Datadog (15 MiB) | — |
| Gateway JSON log sink: any path, plain JSON POSTs (LiteLLM `generic_api`, Kong `http-log`, APISIX) | deltapack `collect` | The listener; we add a converter to GenAI spans (§4.1) | New: normalizers per gateway |
| Recording proxy: HTTP, SSE and WebSocket, keys passed through | deltapack `server`, darkfiber `crates/proxy` | Optional later source: a proxied call becomes a GenAI span (§4.1, phase 4) | New: request/response → span |
| Integration catalogue: 125+ tools, how each enables content capture, what each carries over OTel | deltapack `docs/integrations.md`, README tables | Becomes our source-side docs; the "Forwarding to an observability backend" table seeds the presets (§8) | Rewrite as "point it at the router" |
| Deploy: Compose with Phoenix, k8s manifest, kind tests in CI | deltapack `deploy/`, CI | Pattern for ours; ours is a `Deployment`, not a `StatefulSet` (no volume) | — |
| Fuzz targets on decoders | both repos `fuzz/` | Port the OTLP decode targets | — |

**License and provenance.** Both workspaces declare Apache-2.0, but darkfiber is a private
repository. Copying `crates/otlp` and `crates/router` into this repository is an ownership call,
not a technical one (§11 D1).

### 2.3 How this relates to darkfiber's router

darkfiber's router (TRACE-ROUTER.md, #979) is the **durable** one. Spans are teed to a route
stream on leader0, then delivered per destination by reader groups with leases, dead letters,
rewind and backfill: at-least-once across crashes. This repository is the **stateless** one, the
OpenTelemetry Collector's niche, specialised for GenAI.

They share code, not runtime. When their code diverges, the shared pure parts (decode, encode,
transform, sinks) should live in one crate both depend on (§11 D2). The stateless router can also
have darkfiber's OTLP door as one of its destinations, for teams that want durability for one copy.

---

## 3. Architecture

```
            ┌──────────────────────────── openspans (one process, no disk) ─────────────────────────────┐
 OTel SDK ─►│ receivers           normalize            route                 per-destination pipelines       │
 (HTTP 4318)│ ┌─────────────┐    ┌────────────┐    ┌──────────────┐    ┌───────────────────────────────────┐ │
 OTel SDK ─►│ │ otlp_http   │    │ detect     │    │ rules (first │    │ dest A: transform → encode →      │─┼─► Langfuse
 (gRPC 4317)│ │ otlp_grpc   │──► │ convention │──► │ or all)      │──► │   batch → queue → send/retry      │ │
 Gateways  ►│ │ json_logs   │    │ → canonical│    │ sample       │    │ dest B: …                         │─┼─► Braintrust
 (JSON)     │ │ proxy (opt) │    │   GenAI    │    │ fan-out set  │    │ dest C: … (passthrough fast path) │─┼─► Datadog …
            │ └─────────────┘    └────────────┘    └──────────────┘    └───────────────────────────────────┘ │
            │   tenant/auth by ingest key        /metrics  /healthz  /readyz  /v1/admin/*  /v1/debug/route  │
            └──────────────────────────────────────────────────────────────────────────────────────────────┘
```

- **One canonical model.** Every source becomes darkfiber's `Span` (and `Log`), annotated with a
  `GenAi` view: operation, provider, model, tokens, cost, input and output messages, tools,
  conversation id, error, and latency. Matching and mapping read that view, never a source's
  dialect.
- **Fan-out is a set.** A span goes to the union of the destinations its routes name, each once,
  with the strictest redaction of the routes that sent it there (darkfiber D5, `transform::plan`).
- **Per-destination isolation.** Each destination has its own transform, encoder, batcher, bounded
  queue, sender and breaker. A slow or dead destination only fills its own queue.
- **Passthrough fast path.** When a destination's pipeline is the identity (no redact, no map, no
  filter, same encoding, and every span of the request goes there), the original request bytes are
  forwarded as one request as sent: deltapack's `forward`. This keeps CPU near zero and preserves
  resource/scope grouping for the common "tee to two OTLP backends" case. Requests the router
  stamps with tenant/environment/header attributes, or with a transform, mapping, filter, another
  encoding or a body limit, are rewritten as usual.
- **Language: Rust**, because all the code we bring over is Rust. Runtime: tokio, hyper (HTTP/1
  and h2c), reqwest with rustls (as #979), regex, serde, YAML via `serde_yaml` (or a maintained
  fork; §11 D6).

### Crate layout (one workspace, few crates)

| Crate | What | From |
|---|---|---|
| `otlp` | `Span`/`Log`/`Value`, decode (protobuf, JSON), encode (protobuf, JSON), encodings, bounds | darkfiber `crates/otlp` (pure part) + #979's encoder + deltapack's decompress |
| `router` (lib) | config, normalize, match, sample, transform, map, sinks, queues, metrics | darkfiber #979 `crates/router` (stateless part) |
| `openspans` (bin) | listeners (HTTP, gRPC, admin, metrics), reload, signals, CLI (`run`, `check`, `test`, `doctor`, `presets`) | deltapack `cli` patterns |

Sinks live as modules of `router` (`router::sink::{otlp, webhook, kafka, …}`) behind cargo
features, so a slim build can drop heavy clients such as Kafka. There is no plugin ABI (YAGNI);
adding a sink is a pull request.

---

## 4. Data path in detail

### 4.1 Receivers

| Receiver | Default | Notes |
|---|---|---|
| `otlp_http` | `0.0.0.0:4318` | `POST /v1/traces`, `/v1/logs` (and `/v1/metrics` passed through to OTLP destinations only); protobuf and JSON; gzip, deflate, br, zstd, snappy; answers 200, `partialSuccess` or 400 as OTLP specifies; 429/503 with `Retry-After` when queues are full in `ack: delivered`, or when the global memory cap is hit |
| `otlp_grpc` | `0.0.0.0:4317` | h2c unary Export (deltapack `grpc.rs`); TLS via config or a fronting proxy |
| `json_logs` | on the HTTP port, `/ingest/{format}` | `litellm` (`StandardLoggingPayload`), `kong` (`ai-proxy` payload logs via `http-log`), `apisix`, `openrouter` (Broadcast's webhook), `untrace` (`TracePayload`: drop-in for former untrace users), `generic` (a JSON span with a field map in config). Each converter builds a GenAI span; unknown fields go to attributes |
| `proxy` (phase 4) | off | `/proxy/{upstream}/…`: OpenAI and Anthropic compatible; records request, response and SSE in memory only for the life of the call, then emits one GenAI span. Covers tools with no OTel content: Codex CLI, Cline, Aider, OpenCode, Portkey (deltapack's "Route B" list) |

**Auth and tenancy at the door.** `ingest.auth` takes `none`, `bearer` (a list of keys, each
mapping to a `tenant`) or `header` (`x-router-key`). A tenant selects which `routes` and
`destinations` apply. Single-tenant installs ignore it. `passthrough_headers` lists exporter
headers forwarded to destinations (deltapack's model: the exporter holds the vendor key, so the
router holds no secret).

### 4.2 Normalize

Detect the convention per span. Use the instrumentation scope name and attribute prefixes, in
this order: `gen_ai.*` (semconv, both the ≤1.36 event shapes and the ≥1.37 `gen_ai.input.messages`
shape); OpenInference (`llm.*`, `input.value`, `openinference.span.kind`); OpenLLMetry / Traceloop
(`traceloop.*`, `gen_ai.prompt.{n}.*`); Langfuse (`langfuse.*`); Logfire / Pydantic AI; Vercel
AI SDK (`ai.*`); MLflow; Claude Code and Gemini CLI log records (`/v1/logs`, `session.id`).

Then fill the `GenAi` view. Each detector is a pure function with golden tests: real exports
captured from each SDK, stored under `tests/fixtures/{convention}/`. The integrations deltapack
tested in CI (LiteLLM, Kong, Portkey, OTel Collector, Phoenix) are recorded first.

Normalizing never rewrites the span. Mapping to a destination's dialect happens per destination
(§5.5), so a span sent raw to one destination is exactly what was received.

### 4.3 Route

Evaluate the rules (§5.2) against the span and its `GenAi` view to get `{destination →
transform plan}`. Sampling (§5.3) is decided per trace, so every instance, every route and every
destination keeps or drops a trace whole (`transform::kept`).

**Keeping a trace whole under filters.** Langfuse needs the root span, and Datadog LLM Obs drops
non-GenAI spans. Per-span filters can orphan children. Two modes:

- `trace_scope: span` (default): stateless; each span is judged alone.
- `trace_scope: trace`: a bounded in-memory trace buffer, keyed by trace id, holds spans until the
  root ends or `wait` elapses (default 10 s). Then the trace is routed as a unit, a matched span
  takes its ancestors, and tail sampling becomes possible. The buffer is bounded
  (`max_traces`, `max_bytes`); overflow flushes early and is counted. Across replicas this needs
  trace-affine load balancing (§9.3).

### 4.4 Per-destination pipeline

`filter → transform (redact, enrich, rename) → map → encode → batch → queue → send`

- **Batch**: `max_spans` (512), `max_bytes` (default 1 MiB; preset-specific: New Relic 1 MB,
  Datadog 15 MiB) and `linger` (20 ms). A request over the destination's `max_body` is split, as
  deltapack's `forward_pieces` does.
- **Queue**: bounded in bytes per destination (`queue.max_bytes`, default 64 MiB). Overflow
  policy: `drop_oldest` (default), `drop_newest`, or `block`. `block` pushes back to the receiver,
  which answers 429/`RESOURCE_EXHAUSTED`. A global cap (`limits.memory_bytes`) bounds the sum.
- **Concurrency**: `max_in_flight` requests per destination (default 4). Order is not promised
  across batches (§11 D4); per-trace order is kept within a batch.

### 4.5 Send, retry, breaker, failover

- `step(answer, attempt)` from #979: 2xx is done. 408, 429, 5xx, a timeout or a connection error
  is retried with exponential backoff and full jitter, honouring `Retry-After`, until
  `retry.max_attempts` or `retry.max_elapsed`. Any other 4xx is a drop, counted with its status
  code. With a `dead_letter: <destination>` set (e.g. a webhook or a stdout sink), dropped batches
  go there instead.
- **Circuit breaker** per destination: open after N consecutive failures, half-open probe after a
  cool-down. While open, the queue keeps filling under its overflow policy.
- **Failover**: `failover: [B]` sends to B while A's breaker is open (untrace never documented
  this; Broadcast does not have it).
- **Idempotency-Key** per batch (#979's scheme minus the stream range: a UUID per batch reused on
  each retry).
- **SSRF**: `https` only, and no private or link-local addresses unless `allow_private` (#979's
  guard, checked at connect).

### 4.6 Ack modes

| Mode | 200 to the exporter when | On crash | Use |
|---|---|---|---|
| `received` | decoded and enqueued | queued spans lost; nothing on disk records them, so only drops while running are counted | default; lowest latency on the agent's path |
| `delivered` | every destination with `required: true` answered 2xx for these spans (others still best-effort) | nothing acked is lost; the exporter retries | when one destination must not miss data; costs the exporter waiting up to the slowest required destination (bounded by `ack.timeout`, then 503) |

The exporter's retry after a 503 may duplicate spans at best-effort destinations. That is the
stated trade-off, and those destinations upsert by span id where they can.

---

## 5. Configuration

### 5.1 Shape

One YAML (or JSON) file. Every value can reference `${env:NAME}`, `${file:/path}` or
`${secret:name}`, where secrets come from a mounted file or directory (k8s Secret). It is
validated at load (`deny_unknown_fields`, as #979) and hot-reloaded on change or SIGHUP. A bad
reload is refused and the running config is kept. Env-only mode (`ROUTER_DEST_LANGFUSE_URL=…`)
covers the one-destination quick start.

```yaml
server:
  otlp_http: 0.0.0.0:4318
  otlp_grpc: 0.0.0.0:4317
  admin: 0.0.0.0:8888          # /healthz /readyz /v1/admin/* /v1/debug/route
  metrics: 0.0.0.0:9464
limits:
  memory_bytes: 512MiB
  max_request_bytes: 16MiB
ingest:
  auth: { mode: bearer, keys: { "${secret:acme_key}": acme } }
  ack: { mode: received }       # or: { mode: delivered, timeout: 5s }
  passthrough_headers: []       # e.g. [authorization], with auth mode: header, to forward the exporter's own key

destinations:
  langfuse:
    preset: langfuse            # fills url, headers, encoding, map, limits
    region: eu
    public_key: ${env:LANGFUSE_PUBLIC_KEY}
    secret_key: ${secret:langfuse_sk}
    required: true
  braintrust:
    preset: braintrust
    api_key: ${secret:braintrust}
    project_id: proj_123
  datadog:
    preset: datadog_llmobs
    site: datadoghq.eu
    api_key: ${secret:dd}
    batch: { max_bytes: 15MiB }
  honeycomb:
    preset: honeycomb
    api_key: ${secret:honeycomb}
  audit:
    kind: webhook
    url: https://audit.internal/llm
    signing_secret: ${secret:audit_hmac}
    allow_private: true
  slack_errors:
    kind: webhook
    preset: slack               # formats a short message per errored LLM call
    url: ${secret:slack_hook}

transforms:
  pii:
    redact:
      patterns: [email, phone, credit_card, ssn, iban, ip, api_key, jwt]
      with: hash                 # mask | hash | remove
      key: ${secret:pii_hmac}
  no_content:
    redact: { content: drop }
  cost:
    enrich: { cost: { prices: builtin } }    # gen_ai.usage.cost from tokens and a price table
  env:
    set: { deployment.environment: "${env:ENV}" }

routing:
  mode: all                     # all: union of every matching route | first: first match wins (untrace)
  default: { to: [honeycomb] }  # spans no route matched; omit to drop them (counted)
  routes:
    - name: prod-llm
      when:
        all:
          - resource.deployment.environment: production
          - genai.operation: { in: [chat, text_completion, invoke_agent, execute_tool] }
      sample: { rate: 1.0 }
      transforms: [env, cost]
      to: [langfuse, braintrust]
    - name: expensive-or-failed
      when:
        any:
          - genai.cost_usd: { gt: 0.50 }
          - status: error
          - duration_ms: { gt: 30000 }
      to: [datadog, slack_errors]
    - name: gpt-sampled
      when: { genai.request_model: { glob: "gpt-4*" } }
      sample: { mode: per_session, rate: 0.1 }
      to: [honeycomb]
      transforms: [pii, no_content]
    - name: audit-everything
      to: [audit]
      transforms: [pii]
```

### 5.2 Conditions

- **Fields**: `span.*`, `resource.*`, `scope.name`, `name`, `kind`, `status`, `duration_ms`,
  `tenant`, and the normalized `genai.*`: `operation`, `provider`, `request_model`,
  `response_model`, `input_tokens`, `output_tokens`, `cost_usd`, `conversation_id`, `agent_name`,
  `tool_name`, `has_content`, `error_type`.
- **Operators**: equals, `in`, `glob`, `regex`, `exists`, `gt`/`gte`/`lt`/`lte`, `contains`.
- **Combinators**: `all`, `any`, `not`. A bare map means `all`.
- Regexes compile once at load, each pattern separately (#979's review item 5: joined patterns
  overflowed regex's size limit).

### 5.3 Sampling

| Mode | Key | State |
|---|---|---|
| `rate` (head) | trace id, low 8 bytes (`transform::kept`) | none; consistent across replicas |
| `per_session` | hash of `genai.conversation_id`, else `session.id`, else trace id | none (Broadcast's behaviour) |
| `reservoir` | N traces per window per route | in memory, per replica |
| `adaptive` | target spans per second per route; rate adjusted each window | in memory, per replica |
| `tail` (needs `trace_scope: trace`) | keep if error, slow, costly, or a rate | the trace buffer |

### 5.4 Transforms

| Transform | What |
|---|---|
| `redact.content: drop` | keep only known metadata (`transform::METADATA`, plus `redact.keep`) and numbers that are not content, so an unknown field cannot leak; Broadcast's "Privacy Mode" |
| `redact.attributes` | drop by name or glob, from span, events, links and resource |
| `redact.patterns` + `with` | built-ins: `email`, `phone`, `credit_card` (Luhn-checked), `ssn`, `iban`, `ip`, `api_key` (`sk-…`, `AKIA…`, `ghp_…`, …), `jwt`, `private_key`, `secret` (a value by its name, flag or header, then everywhere in the same span or record), `url_password`, `home_path`; plus custom regex. `mask` (`[REDACTED]`), `hash` (HMAC-SHA256 with a key, so joins still work), `remove` |
| `include_only` | an allowlist of attributes (untrace's) |
| `truncate` | cap any string at N bytes, marking `…[truncated n]` |
| `set` / `rename` / `delete` | static enrichment, schema touch-ups |
| `enrich.cost` | `gen_ai.usage.cost` from tokens × a built-in price table (overridable per model) |
| `enrich.tenant` | `router.tenant`, `router.route` attributes |

Redaction applies before mapping, so a destination never receives what its routes redact. It is
idempotent and leaves no match behind (#979's props: carry them over).

### 5.5 Mapping per destination

`map:` picks the dialect a destination reads best. Presets set it, and it can be overridden.
**Built** for `raindrop` (`genai_1_37`); the other rows below do not set theirs yet.

| `map` | For | What it does |
|---|---|---|
| `none` | any OTLP backend | as received |
| `genai_1_37` | Datadog LLM Obs, newer backends | content into `gen_ai.input.messages` / `gen_ai.output.messages` from any source shape |
| `genai_legacy` | older readers | `gen_ai.prompt.*` / `gen_ai.completion.*` and message events |
| `openinference` | Phoenix, Arize AX | `llm.*`, `input.value`, `openinference.span.kind` |
| `langfuse` | Langfuse | `langfuse.observation.*`, `langfuse.trace.*` and usage and cost fields, so it shows generations |
| `genai_only` | Datadog LLM Obs, Braintrust | keep GenAI spans and, with `trace_scope: trace`, their ancestors |
| native encoders | §8 group B | a vendor's own JSON API |

Each mapping pins the semconv version it targets and has round-trip property tests: the GenAI
fields it claims survive.

---

## 6. Security

1. **SSRF**: https only and public addresses only by default, judged at connect, including the
   IPv4 address inside NAT64, 6to4 and IPv4-compatible forms (#979).
2. **No content at rest**: there is no disk. Logs never contain span content or headers. Debug
   logging of payloads is a separate flag, off by default, which warns at start.
3. **Secrets** only by reference. They never appear in `/metrics` labels, admin answers or logs.
   They are re-read when their file changes.
4. **Ingest**: body and inflate bounds (`MAX_REQUEST`, `MAX_VALUES`, `MAX_DEPTH`) carried over
   from darkfiber's door, which fixed real blow-ups in review (#696).
5. **Webhooks** are signed (`X-Router-Signature: t=…,v1=HMAC`), with a timestamp against replay.
6. **The container** runs as non-root on distroless, with a read-only root filesystem and no
   capabilities.
7. **Fuzzing**: the OTLP decoders, the JSON-log converters and the config parser.

---

## 7. Operations

- **`/metrics`** (Prometheus). Bounded labels only: no per-trace or per-conversation labels, and
  destination names escaped (#979's `Metrics`, extended):
  - `router_received_spans_total{receiver,tenant}`
  - `router_spans_total{destination,outcome}`, where outcome is `delivered`, `rejected`, `sampled_out`,
    `filtered`, `dropped_overflow`, `dropped_4xx`, `dropped_retries`, `dropped_shutdown` or
    `dead_lettered`
  - `router_requests_total{destination,code}`
  - `router_send_seconds{destination}` (histogram)
  - `router_queue_bytes{destination}`
  - `router_breaker_state{destination}`
  - `router_ingest_to_send_seconds` (end-to-end latency: the "sub-50 ms P95" claim is measured
    here)
  - `router_config_reloads_total{result}`
  - `router_trace_buffer_traces`
- **Health**: `/healthz` (process up). `/readyz` goes false when the memory cap is above its
  high-water mark or the config failed to load, so k8s stops sending traffic.
- **Admin API** (read-only, on its own port; token optional):
  - `GET /v1/admin/destinations`: each destination's state, queue, breaker, last error and last
    success.
  - `GET /v1/admin/config`: effective config with secrets redacted.
  - `POST /v1/debug/route`: send a span (OTLP JSON) and get back which routes matched, the
    sampling decision, and each destination's transformed payload. Nothing is sent. This is
    untrace's route testing.
- **CLI**:
  - `openspans check config.yaml` validates the config.
  - `openspans test config.yaml span.json` runs route testing offline.
  - `openspans presets` lists the presets and their fields.
  - `openspans run`.
- **Self-telemetry**: structured JSON logs. Optional OTLP self-traces go to a separate endpoint,
  never through the router (no loops).
- **Graceful shutdown**: stop accepting, flush queues for `shutdown.drain` (default 20 s), and
  count what is left as `dropped_shutdown`.

---

## 8. Destinations

The target is **25 at launch** (phases 1–2) and 40+ later. Most of the count is cheap: one OTLP
sink with presets. A preset is data: URL template, header template, required fields, encoding
(protobuf or JSON), `map`, body limit and docs link. Presets come from deltapack's "Forwarding to
an observability backend" table and darkfiber TRACE-ROUTER §1, and each is verified against the
vendor's docs on the day it lands (status column).

### A. OTLP/HTTP presets (one sink, `kind: otlp`)

| # | Preset | Endpoint (from deltapack docs) | Auth fields | `map` | Status |
|---|---|---|---|---|---|
| 1 | `langfuse` | `https://{cloud,us.cloud}.langfuse.com/api/public/otel`, or self-hosted | Basic pk:sk, `x-langfuse-ingestion-version: 4` | `langfuse` | verified end-to-end by deltapack |
| 2 | `phoenix` | `http://host:6006` | Bearer (optional) | `openinference` | in deltapack CI |
| 3 | `arize_ax` | `https://otlp.arize.com` | `arize-space-id`, `authorization` | `openinference` | docs |
| 4 | `langsmith` | `https://{,eu.}api.smith.langchain.com/otel` | `x-api-key` | `none` | docs |
| 5 | `braintrust` | `https://api.braintrust.dev/otel` | Bearer, `x-bt-parent: project_id:…` | `genai_only` | docs |
| 6 | `opik` | Comet cloud or self-hosted `/api/v1/private/otel` | `Authorization`, `projectName`, `Comet-Workspace` | `none` | docs |
| 7 | `weave` | `https://trace.wandb.ai/otel` | `wandb-api-key`; protobuf only | `none` | docs |
| 8 | `mlflow` | `http://host:5000` | `x-mlflow-experiment-id` | `none` | docs |
| 9 | `logfire` | `https://logfire-{us,eu}.pydantic.dev` | write token | `none` | docs |
| 10 | `traceloop` | `https://api.traceloop.com` | Bearer | `none` | docs |
| 11 | `laminar` | `https://api.lmnr.ai` | Bearer | `none` | docs |
| 12 | `datadog` / `datadog_llmobs` | site's OTLP intake | `dd-api-key`, `compute_stats: true` (LLM Obs: `dd-otlp-source: llmobs`, `dd-llmobs-enabled: true`); 15 MiB cap | `none` / `genai_1_37` + `genai_only` | docs |
| 13 | `honeycomb` | `https://api{,.eu1}.honeycomb.io` | `x-honeycomb-team` | `none` | docs |
| 14 | `grafana_cloud` | `https://otlp-gateway-{zone}.grafana.net/otlp` | Basic instance:token | `none` | docs |
| 15 | `new_relic` | `https://otlp{,.eu01}.nr-data.net` | `api-key`; **1 MB cap** → split | `none` | docs |
| 16 | `dynatrace` | `https://{env}.live.dynatrace.com/api/v2/otlp` | Bearer; protobuf only | `none` | docs |
| 17 | `signoz` | `https://ingest.{region}.signoz.cloud:443` | `signoz-ingestion-key` | `none` | docs |
| 18 | `clickstack` | `http://host:4318` | `authorization` | `none` | docs |
| 19 | `elastic` | managed OTLP endpoint | `ApiKey` | `none` | docs |
| 20 | `splunk` | `ingest.{realm}.observability.splunkcloud.com/v2/trace/otlp` (custom path: deltapack's `--forward` could not do this; ours takes a full URL) | `X-SF-Token` | `none` | docs |
| 21 | `axiom` | `https://{region}.aws.edge.axiom.co/v1/traces` | Bearer, `X-Axiom-Dataset` | `none` | docs |
| 22 | `jaeger` / `tempo` | self-hosted OTLP | — | `none` | trivially testable in CI |
| 23 | `otel_collector` | `http://host:4318` | as configured | `none` | in deltapack CI |
| 24 | `langwatch` | OTLP endpoint | Bearer | `none` | to verify |
| 25 | `helicone` | OTLP or native (B) | — | — | to verify which |
| 26 | `keywords_ai`, `galileo`, `honeyhive`, `agenta`, `lunary`, `patronus`, `sentry` | OTLP where offered | — | — | to verify, one by one; promoted from B when an OTLP door exists |
| 27 | `raindrop` | `https://api.raindrop.ai/v1/traces` (traces only) | Bearer write key, `x-raindrop-project-id`; protobuf only; 32 MiB cap | `genai_1_37` (the preset's default) | docs, read 16 Dec 2026 |
| 28 | `magpie` | `{url}` (self-hosted; default `127.0.0.1:4318`) | optional Bearer `mgp_` key (`--auth keys`) | `none` | run by hand, 20 Dec 2026 |
| 29 | `clawmetry` | `{url}` (its dashboard port, `127.0.0.1:8900`) | `x-clawmetry-key` from another host, none on loopback; JSON by default | `none` | run by hand, 20 Dec 2026 |
| 30 | `cetra` | `https://{eu1,us1}.cetra.sh/v1/traces` (traces only) | Bearer `sk-cetra-` key | `none` | its code, read 19 Dec 2026; self-hosted run by hand 20 Dec |

Also `otlp_grpc` as a transport option on any preset, for collectors that only take gRPC.

### B. Native-API sinks (an encoder each; phase 3)

For vendors whose native API shows more than their OTLP door, or who have no OTLP door. Each needs
an encoder from the canonical `GenAi` view to the vendor's JSON. All are **to verify** against
current docs before building.

- `langfuse_ingestion`: Langfuse's batch ingestion API, with trace, generation and span events.
- `helicone_logs`: Helicone's custom logging API.
- `posthog_llm`: PostHog's `$ai_generation`, `$ai_trace` and `$ai_span` events via capture.
- `datadog_llmobs_api`: the LLM Obs spans API, with no 3–5 minute OTLP delay (to verify).
- `keywords_ai`: Keywords AI's request logging API.

### C. Transport sinks (phase 2–3)

| Sink | Format | Notes |
|---|---|---|
| `webhook` | JSON per span or per batch (NDJSON); `format: canonical \| otlp_json \| untrace` | HMAC-signed; presets `slack`, `discord`, `pagerduty` (templated one-liners for errors and cost alerts); `method: POST|PUT`; mTLS |
| `kafka` | OTLP protobuf or JSON; key = trace id | feature-gated (`rdkafka` or `rskafka`; §11 D6) |
| `nats` | same | JetStream optional |
| `gcp_pubsub`, `aws_kinesis` / `firehose`, `aws_sqs`, `azure_event_hubs` | same | phase 3, feature-gated |
| `s3` / `gcs` / `azure_blob` | NDJSON or OTLP files, rolled by size or time **in memory** | still no router state: a file is written once its in-memory batch closes |
| `clickhouse` | HTTP `INSERT … FORMAT JSONEachRow` into an `otel_traces`-shaped table | phase 3 |
| `elasticsearch` / `opensearch` | `_bulk` | phase 3 |
| `bigquery` | Storage Write API | later |
| `darkfiber` | OTLP to darkfiber's door: durability, replay and darkfiber's own router behind this one | phase 1 for free (it is `otlp`) |
| `stdout` / `file` | pretty or NDJSON | debugging and the dead-letter default |

Count at the end of phase 2 is 23 OTLP presets + webhook (+2 presets) + kafka + nats + stdout +
s3, roughly 29 destinations. Phase 3 adds 5 native APIs and 7 transports.

---

## 9. Deployment

### 9.1 Artefacts

- A static binary (`x86_64` and `aarch64`, musl) on GitHub releases, plus a Homebrew formula
  (deltapack's `Formula/` pattern).
- An OCI image `ghcr.io/openspans/openspans`: multi-arch, distroless, non-root, ~15 MB,
  signed with cosign, with an SBOM.
- Config by file (`/etc/openspans/config.yaml`) or env only.

### 9.2 Docker and Compose

`deploy/docker-compose.yml` runs the router with Jaeger, Phoenix and Langfuse (self-hosted) as
three destinations, plus a demo agent (OTel Python SDK with OpenAI-compatible mock responses).
`docker compose up` shows the same trace in all three. CI runs it on every pull request, as
deltapack's CI does with Phoenix.

### 9.3 Kubernetes

- **Manifests** (`deploy/k8s/`): `Deployment` (no volume), `Service` (4318, 4317, 9464, 8888),
  `ConfigMap`, `Secret`, `HorizontalPodAutoscaler` (CPU and `router_queue_bytes`),
  `PodDisruptionBudget`, `ServiceMonitor`, `NetworkPolicy` (egress to 443 only by default). Probes
  use `/healthz` and `/readyz`. `preStop` plus `terminationGracePeriodSeconds` exceed
  `shutdown.drain`.
- **Helm chart** (`deploy/helm/openspans`): values cover the config inline or from an
  existing ConfigMap, secrets from existing Secrets, replicas or HPA, resources, ServiceMonitor,
  and ingress for OTLP/HTTP.
- **Modes**: gateway `Deployment` (default); `DaemonSet` (node-local, agents send to
  `$NODE_IP:4318`); sidecar (with a snippet).
- **Trace-affine scaling** (needed only for `trace_scope: trace` and tail sampling): put an OTel
  Collector `loadbalancing` exporter in front, keyed by trace id, or route by `traceparent` with a
  consistent-hash ingress. Documented, not built.
- CI deploys the manifests and the chart on `kind` (deltapack's pattern) and asserts a span
  reaches a Jaeger destination.

### 9.3a One-click PaaS deploys (built)

`render.yaml` (Render Blueprint) and `deploy/cloudrun/app.json` (Cloud Run button) run the env
quick start from the pinned image, with a generated `OPENSPANS_KEY`. The quick start refuses
to start without a key, so no deploy of it is an open relay. OTLP/HTTP only (one port each).

### 9.4 Config reload in k8s

Watch the mounted ConfigMap's symlink swap (kubelet's atomic update), validate, swap the config
atomically, then rebuild only the changed destinations. Their queues are kept when the
destination's identity (name + kind + URL) is unchanged.

---

## 10. Phases

Sizes: S ≈ a few days, M ≈ 1–2 weeks, L ≈ 3+ weeks, one engineer, each with its tests. We work
test-first as both source repositories' AGENTS.md require: the failing test is named in each
pull request, there are property tests for the pure parts, and there is an end-to-end scenario per
promise.

### Phase 0: scaffold and import (S–M) — built

| # | Pull request |
|---|---|
| P0.1 | Workspace, CI (fmt, clippy `-D warnings`, test, deny, MSRV), AGENTS.md (TDD + Ponytail, from deltapack), license |
| P0.2 | `otlp` crate: import darkfiber `crates/otlp`'s pure decoder and #979's encoder **with their props tests**; cut the gateway deps; add deltapack's decompress; port the fuzz targets |
| P0.3 | `router` crate: import #979's `transform.rs` and its props, and the stateless half of `lib.rs` (`Destination`, `Retry`, `step`, `backoff`, SSRF, secrets, `Metrics`) with its props |

Exit: imported tests green here, and `cargo fuzz` runs.

### Phase 1: MVP, "one binary, my traces to three tools" (≈ 4 weeks) — built

| # | Pull request | Size |
|---|---|---|
| P1.1 | Receivers: OTLP/HTTP (protobuf and JSON, encodings), OTLP/gRPC (deltapack `grpc.rs`); bounds; answers | M |
| P1.2 | Config: YAML, `${env}`/`${file}`/`${secret}`, validation, `check`; hot reload | M |
| P1.3 | Pipeline: route (`all`/`first`, full condition set), head and session sampling, fan-out set, per-destination queue, batching, overflow policies, retry, breaker, passthrough fast path, body splitting | L |
| P1.4 | Sinks: `otlp` with presets 1–23, `stdout` | M |
| P1.5 | Transforms: redact (content, attributes, built-in PII set, mask/hash/remove), `include_only`, truncate, set/rename/delete | M |
| P1.6 | Ops: `/metrics`, `/healthz`, `/readyz`, admin destinations, graceful drain | S |
| P1.7 | Docker image, Compose demo, k8s manifests, kind and Compose in CI | M |

Exit criteria:

- Compose demo: a trace in Jaeger, Phoenix and Langfuse within 1 s.
- p95 ingest-to-send under 50 ms at 5k spans/s on one core, measured by `router_ingest_to_send_seconds`.
- A dead destination does not slow the others (an end-to-end scenario).
- Overflow is counted.
- Manual check with real accounts on Langfuse, Braintrust, LangSmith, Datadog and Honeycomb. **Open**: see [release.md](release.md).

### Phase 2: "as configurable as untrace, and more" (≈ 4 weeks) — built, except APISIX

- Normalizers for every convention in §4.2, with golden fixtures recorded from real SDKs (start
  with deltapack's CI-tested set). **Done** (`normalize.rs` and
  `crates/router/tests/fixtures/conventions/`, captured 2026-12-17 from the listed SDK versions).
- Mappings: `langfuse`, `openinference`, `genai_1_37`, `genai_legacy`, `genai_only`. **Done**
  (`map.rs`; `genai_only` does not keep ancestors until `trace_scope: trace`).
- `enrich.cost` (price table as data, refreshed by release). **Done** (`cost.rs`).
- Sampling: reservoir, adaptive, per-session, A/B salt and offset, cost budget. **Done**
  (`sample.rs`). Tail sampling waits for `trace_scope: trace` (phase 3).
- `ack: delivered` with `required` destinations.
- Failover destinations; dead-letter sink.
- Sinks: `webhook` (+ `slack`, `discord`, `untrace` format), `kafka`, `nats`,
  `s3`.
- `json_logs` receiver: LiteLLM, Kong, OpenRouter Broadcast, untrace `TracePayload`,
  generic. **Done**; the APISIX converter is **not built** (use `generic`).
- Multi-tenant ingest keys.
- Route testing: `POST /v1/debug/route`, `openspans test`.
- Helm chart.
- Docs: a "send from X" page per source, adapted from deltapack's `integrations.md` (125+ tools),
  and a page per destination.

### Phase 3: breadth (≈ 4–6 weeks) — partly built

Built: `posthog`, `clickhouse`, `elasticsearch` / `opensearch`, `s3`. Not built: the rest below.

- Native-API sinks (§8 B) and the remaining transports (§8 C).
- `trace_scope: trace` buffer and tail sampling.
- Recording proxy receiver (OpenAI and Anthropic compatible, SSE; WebSocket later).
- OTLP/gRPC as an egress option.
- Self-traces.
- A per-sink contract test suite in CI against official local images where they exist (Phoenix,
  Langfuse, Jaeger, Tempo, SigNoz, ClickStack, MLflow, OTel Collector, Kafka, NATS, MinIO) and
  recorded fixtures where they do not.
- Usage from every harness: tokens and cost from the agents that report them in log records or
  metrics, not spans (Codex CLI, Gemini CLI, Pi), in the same `genai.*` view.

### Later, only when asked

- A UI.
- A config API with write access.
- An OTTL-like expression language.
- A WASM transform hook.

---

## 11. Decisions to take

| # | Decision | Recommendation |
|---|---|---|
| D1 | Copy darkfiber's `crates/otlp` and #979's `crates/router` into this repository (darkfiber is private) | Yes, the pure parts only: both are Apache-2.0 in their workspace manifest, and no leader0 or Icecore code is needed. Record the source commits in each imported file's header |
| D2 | Long term: one shared crate (`genai-otlp` + `genai-transform`) both routers depend on, or let them fork | Share once #979 merges and P0 lands: publish the pure crates from **this** repo, and have darkfiber depend on them |
| D3 | Language | Rust (all the code we bring over is Rust; a static binary; no GC pauses on the hot path) |
| D4 | Ordering across batches per destination | Not promised; `max_in_flight: 1` restores it for a destination that needs it |
| D5 | Default ack mode | `received` (lowest latency on the agent's path); `delivered` opt-in per install |
| D6 | Kafka client and YAML parser crates | `rskafka` (pure Rust, no C build) unless a feature gap appears; YAML via a maintained `serde_yaml` successor, checked at P1.2 |
| D7 | Which native-API sinks (§8 B) are worth the encoder | Only where the vendor's OTLP door loses information or doesn't exist: decide per vendor at phase 3 with a fixture diff |
| D8 | Name and license of this repository | `openspans`, Apache-2.0 (as deltapack) |
| D9 | Is there a hosted version | Yes: OpenSpans Cloud (openspans.com/cloud, early access), a separate product outside this repository. The line: what fits in one router's bounded memory stays here, under Apache-2.0 (route budgets, reservoir and adaptive sampling, the planned trace buffer); what needs durable or fleet-wide storage is Cloud (the trace archive and replay, the spend ledger by team, user and model, team budgets that hold across replicas, alerts on them, the export for finance). Cloud reads what this router writes (OTLP, `gen_ai.usage.cost`, `router.tenant`), so a self-hosted router sends it the README's usage copy (an `include_only` allowlist with `enrich.cost`) as one more destination. Nothing that fits here is held back for Cloud |

## 12. Risks

| Risk | Mitigation |
|---|---|
| Vendor endpoints and auth drift; GenAI semconv still in Development | Presets are data with a docs link and a "verified on" date; mappings pin a semconv version; contract tests per sink; a release can ship preset updates only |
| Memory blow-up under a destination outage | Per-destination and global byte caps; drop policies; `/readyz` sheds load; overflow counted |
| Users expect durability | §1's contract in the README's first screen; `ack: delivered`; the `darkfiber` destination for real durability |
| Huge agent spans (MB-sized prompts) | Request bounds from darkfiber's door; body splitting per destination; `truncate` |
| Trace-scope features need affinity | Off by default; documented load-balancer recipe |
| PII leaks through a path redaction missed (events, links, resource) | Redaction over every string field, with #979's "no match left, idempotent" property tests carried over and extended to events, links and resources |
| 40 sinks become 40 maintenance burdens | Most are presets of one sink; native encoders only by D7; each sink has a contract test or it is not shipped |
