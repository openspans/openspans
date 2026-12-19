# Destinations

Every destination is an entry under `destinations:`. It is either a **`kind`** (a protocol and its
fields) or a **`preset`** (a vendor: the url and headers are filled from the few fields it needs).
`openspans presets` lists the presets with their fields; this page says what each does.
Secrets are always `${env:NAME}`, `${file:/path}` or `${secret:name}`, never literals.

Each integration that runs in a container is smoke tested nightly and on sink changes
([integrations.md](integrations.md)). **Status words.** *Checked* means a test sends to a fake receiver and asserts the url, headers
and body. *Not checked live* means no account was used: the endpoint, header names and limits come
from the vendor's docs and deltapack's table, and must be checked by hand before a release.

## Fields every destination takes

```yaml
destinations:
  name:
    allow_private: false     # plain http and private addresses are refused unless true
    gzip: true               # default true for OTLP, false for the others
    required: false          # `ack: delivered` waits for this one
    max_body: 15MiB          # unset: no splitting; bigger requests are split into pieces that fit (a preset may set it)
    max_in_flight: 4         # concurrent sends
    batch: {max_spans: 512, max_bytes: 1MiB, linger: 20ms}
    queue: {max_bytes: 64MiB, overflow: drop_oldest}   # or drop_newest, or block
    retry: {max_attempts: 5, max_backoff: 30s, timeout: 10s}   # max_elapsed (e.g. 5m) is unset: only max_attempts counts
    breaker: {failures: 5, cooldown: 30s}
    failover: [other]        # takes this one's batches while its breaker is open
    dead_letter: other       # takes batches this one drops (a 4xx, retries spent)
    headers: {x-extra: "${env:X}"}   # win over a preset's
    logs: true               # also OTLP logs (see sources.md)
    map: langfuse            # the dialect spans are rewritten into (routing.md); unset: the preset's, else none
```

- **Concurrency.** Passthrough takes one send slot per export. If the queue fills while the
  collector has capacity, raise `max_in_flight` on that destination in steps. Watch queue
  bytes, overflow, retries and downstream 429s. A shorter `batch.linger` can help transformed
  routes at low load. See the [stress scenarios](performance.md).
- **Overflow.** `drop_oldest` (default) makes room by dropping the oldest queued spans and keeps
  the newest. `drop_newest` drops the arriving span. `block` makes ingest answer 429 with
  `Retry-After` when a queue the export is routed to is at least 90% full or cannot fit the whole
  export right now. No destination receives any of a refused export, and a refused export counts
  nothing and spends no budget. An export bigger than the queue's whole `max_bytes` can never be
  taken, so it is refused with 413 (no `Retry-After`; gRPC INVALID_ARGUMENT, which exporters do
  not retry) and its spans are counted `dropped_overflow`: split it or raise the byte limit. Every
  other drop is counted `dropped_overflow` too.
- **Retry.** 408, 429, 5xx, a timeout or a connection error is retried with full-jitter backoff,
  honouring `Retry-After` (seconds or an HTTP-date, held to `max_backoff`) until `max_attempts` or
  `max_elapsed`; then the spans are `dropped_retries`. Any other 4xx is `dropped_4xx` at once.
- **Breaker.** After `failures` sends in a row that failed (no answer, 408, 5xx) it opens
  (`router_breaker_state` 1). New batches wait in the queue (under the overflow policy), or go to
  `failover` (counted `failed_over` here, and by the other destination as its own). After
  `cooldown` one probe is sent (2); an answer closes it (0).
- **Dead letter.** Dropped batches go to the named destination (a `file`, `stdout` or `webhook`
  makes sense) and are counted `dead_lettered`. `failover` and `dead_letter` may not loop.
- **Splitting.** A request over `max_body` is split in halves until each fits; a single span over it
  is sent alone, and counted if the destination refuses it. `router_split_requests_total` counts
  the extra requests.
- Every send is timed in `router_send_seconds{destination}`.

## OTLP presets (`kind: otlp`)

All send OTLP/HTTP protobuf to `…/v1/traces` (or the vendor's path), gzip, with an
`Idempotency-Key` per batch. `encoding: json` sends OTLP/JSON (not for protobuf-only vendors).
Both encodings keep resource and scope schema URLs separate for spans and logs. OTLP JSON
and route previews include nonzero span drop counts for attributes, events and links.
A `url:` replaces a preset's host (self-hosted, proxy, test). Fields in *italics* are optional.
A preset may set the destination's `map:` (only `raindrop` does); the destination's own `map:` wins,
`map: none` included.

| Preset | Fields | Endpoint | Notes | Status |
|---|---|---|---|---|
| `langfuse` | `public_key`, `secret_key`, *region* eu/us, *url* | `cloud.langfuse.com/api/public/otel/v1/traces` | Basic auth, `x-langfuse-ingestion-version: 4`; pair with `map: langfuse` | verified 2026-12-17: end to end by deltapack; tier 2 smoke when secrets are set |
| `phoenix` | `url`, *api_key* | `{url}/v1/traces` | Bearer if a key | verified 2026-12-17: container in e2e and smoke test |
| `arize_ax` | `space_id`, `api_key` | `otlp.arize.com/v1/traces` | headers `arize-space-id`, `authorization` (the key, no scheme); pair with `map: openinference` | unverified as of 2026-12-17: docs read 16 Dec 2026; tier 2 smoke when secrets are set |
| `langsmith` | `api_key`, *region* us/eu, *project* | `api.smith.langchain.com/otel/v1/traces` | `x-api-key`, `Langsmith-Project` | unverified as of 2026-12-17: docs read; tier 2 smoke when secrets are set |
| `braintrust` | `api_key`, `project_id` | `api.braintrust.dev/otel/v1/traces` | Bearer, `x-bt-parent: project_id:…` | unverified as of 2026-12-17: docs read; tier 2 smoke when secrets are set |
| `opik` | `api_key`, *project*, *workspace*, *url* | `www.comet.com/opik/api/v1/private/otel/v1/traces` | self-hosted: `url: http://host:5173` | unverified as of 2026-12-17: docs read; tier 2 smoke when secrets are set |
| `weave` | `api_key` | `trace.wandb.ai/otel/v1/traces` | **protobuf only**; header `wandb-api-key` | unverified as of 2026-12-17: docs read; tier 2 smoke when secrets are set |
| `mlflow` | `url`, `experiment_id` | `{url}/v1/traces` | MLflow 3.6+ | unverified as of 2026-12-17: docs read; tier 2 smoke when secrets are set |
| `logfire` | `api_key`, *region* us/eu | `logfire-{region}.pydantic.dev/v1/traces` | write token | unverified as of 2026-12-17: docs read; tier 2 smoke when secrets are set |
| `traceloop` | `api_key` | `api.traceloop.com/v1/traces` | Bearer | unverified as of 2026-12-17: docs read; tier 2 smoke when secrets are set |
| `laminar` | `api_key` | `api.lmnr.ai/v1/traces` | Bearer | unverified as of 2026-12-17: docs read; tier 2 smoke when secrets are set |
| `datadog` | `api_key`, *site* | `otlp.{site}/v1/traces` | `dd-api-key`, `compute_stats: true` (Datadog computes no trace metrics without it; `headers: {compute_stats: "false"}` turns it off); **15 MiB** body cap (split) | unverified as of 2026-12-17: docs read 16 Dec 2026; intake host not listed by Datadog; tier 2 smoke when secrets are set |
| `datadog_llmobs` | `api_key`, *site* | as `datadog` | adds `dd-otlp-source: llmobs` and `dd-llmobs-enabled: true` (`dd-otlp-source` alone turns no span into an LLM Observability trace); no `compute_stats`; pair with `map: genai_1_37` | unverified as of 2026-12-17: docs read 16 Dec 2026; intake host not listed by Datadog; tier 2 smoke when secrets are set |
| `honeycomb` | `api_key`, *region* us/eu, *dataset* | `api.honeycomb.io/v1/traces` | `x-honeycomb-team` | unverified as of 2026-12-17: docs read; tier 2 smoke when secrets are set |
| `grafana_cloud` | `zone`, `instance_id`, `api_key` | `otlp-gateway-{zone}.grafana.net/otlp/v1/traces` | Basic instance:token | unverified as of 2026-12-17: docs read; tier 2 smoke when secrets are set |
| `new_relic` | `api_key`, *region* us/eu | `otlp.nr-data.net/v1/traces` | `api-key`; **1 MB** body cap (split) | unverified as of 2026-12-17: docs read; tier 2 smoke when secrets are set |
| `dynatrace` | `env_id`, `api_key` | `{env_id}.live.dynatrace.com/api/v2/otlp/v1/traces` | **protobuf only**; Bearer | unverified as of 2026-12-17: docs read; tier 2 smoke when secrets are set |
| `signoz` | `api_key`, *region* us/eu/in | `ingest.{region}.signoz.cloud:443/v1/traces` | `signoz-ingestion-key` | unverified as of 2026-12-17: docs read; tier 2 smoke when secrets are set |
| `clickstack` | `url`, `api_key` | `{url}/v1/traces` | `authorization` = the key | unverified as of 2026-12-17: docs read; tier 2 smoke when secrets are set |
| `elastic` | `url`, `api_key` | `{url}/v1/traces` | `Authorization: ApiKey …` | unverified as of 2026-12-17: docs read; tier 2 smoke when secrets are set |
| `splunk` | `realm`, `api_key` | `ingest.{realm}.observability.splunkcloud.com/v2/trace/otlp` | `X-SF-Token`; the path is not `/v1/traces`; the legacy `ingest.{realm}.signalfx.com` also works (`url:`) | unverified as of 2026-12-17: docs read 16 Dec 2026; tier 2 smoke when secrets are set |
| `axiom` | `api_key`, `dataset`, *region* us-east-1/eu-central-1 | `{region}.aws.edge.axiom.co/v1/traces` | Bearer, `X-Axiom-Dataset`; *region* is the dataset's edge deployment (Settings › General), `us-east-1` by default | unverified as of 2026-12-17: docs read 16 Dec 2026; tier 2 smoke when secrets are set |
| `jaeger` | `url` | `{url}/v1/traces` | | verified 2026-12-17: container in e2e and smoke test |
| `tempo` | `url` | `{url}/v1/traces` | | verified 2026-12-17: container in smoke test |
| `otel_collector` | `url` | `{url}/v1/traces` | a `url` that ends in `/traces` is used as is | verified 2026-12-17: container in e2e and smoke test |
| `lotel` | `url`, `api_key` | `{url}/v1/traces` | [lotel](https://lotel.io), a local OTLP/HTTP store on DuckDB with bounded retention: its default `:4318` is OpenSpans' own, so on one machine start it with `LOTEL_OTLP_ADDR=127.0.0.1:4319` and set `url: http://127.0.0.1:4319`, `allow_private: true`; Bearer ingest token (`LOTEL_INGEST_TOKEN`); stores logs and metrics too, so `logs: true` sends Claude Code's events | unverified as of 2026-12-19: lotel's docs read 19 Dec 2026; not checked against a running lotel |
| `ai_observer` | `url`, *api_key* | `{url}/v1/traces` | [AI Observer](https://github.com/tobilg/ai-observer), a single-binary store on DuckDB for coding agents: its defaults (`:4318`, gRPC `:4317`) are OpenSpans' own, so on one machine start it with `AI_OBSERVER_OTLP_PORT=4319 AI_OBSERVER_OTLP_GRPC_PORT=off` and set `url: http://127.0.0.1:4319`, `allow_private: true`; Bearer token only when `AI_OBSERVER_AUTH_TOKEN` is set; stores logs and metrics too, so `logs: true` sends Claude Code's and Codex's events; **10 MiB** body cap (split) | unverified as of 2026-12-19: read from its ingest code and docs; not run against it |
| `clawmetry` | `url`, *api_key* | `{url}/v1/traces` | [ClawMetry](https://github.com/vivekchand/clawmetry), observability for agent runtimes (Claude Code, Codex, OpenClaw and more): set `encoding: json` (protobuf needs the `clawmetry[otel]` extra, which its installer leaves out, and answers 501 without it); `url: http://127.0.0.1:8900`, `allow_private: true` (its dashboard port, which always takes OTLP; its `:4318` listener steps aside when OpenSpans has the port); no key from loopback, `x-clawmetry-key: cmk_…` from another host; stores logs too; **8 MiB** body cap (split) | verified 2026-12-20: by hand against clawmetry 0.12.972 (PyPI): OTLP/JSON traces stored, protobuf refused without `[otel]`; not in CI |
| `magpie` | `url`, *api_key* | `{url}/v1/traces` | [Magpie](https://github.com/magpiedb/magpie), a trace store for agents: its defaults (`:4318`, `:4317`) are OpenSpans' own, so start it with `--http-addr 127.0.0.1:4319 --grpc-addr 127.0.0.1:4320` and set `url: http://127.0.0.1:4319`, `allow_private: true`; Bearer `mgp_…` key only with `--auth keys`; `/v1/logs` keeps GenAI events only; without keys it answers only `localhost` or an IP, so a service name such as `http://magpie:4318` needs `--allowed-host magpie`; **64 MiB** body cap (split) | verified 2026-12-20: by hand against magpie-server 0.2.1 (source): traces stored with and without `--auth keys`; a wrong key and the host check refuse; not in CI |
| `otelop` | `url` | `{url}/v1/traces` | [otelop](https://github.com/mashiro/otelop), a local viewer on DuckDB for coding agents: its defaults (`:4318`, `:4317`) are OpenSpans' own and `:4319` is its UI, so start it with `OTELOP_OTLP_HTTP=127.0.0.1:4320 OTELOP_OTLP_GRPC=127.0.0.1:4321` and set `url: http://127.0.0.1:4320`, `allow_private: true`; no auth; stores logs and metrics too; a 200 does not promise it stored the batch (its write queue drops when full); **20 MiB** body cap (split) | unverified as of 2026-12-19: read from its ingest code and docs; not run against it |
| `spoor` | `url` | `{url}/v1/traces` | [spoor](https://github.com/jhisse/spoor), local LLM observability in one SQLite file: its default `:4318` is OpenSpans' own, so start it with `SPOOR_INGEST_ADDR=127.0.0.1:4319` (as its collector recipe does) and set `url: http://127.0.0.1:4319`, `allow_private: true`; no auth; **traces only** (logs are answered and dropped); **8 MiB** body cap (split; its OTLP/JSON limit) | unverified as of 2026-12-19: read from its ingest code and docs; not run against it |
| `langwatch` | `api_key` | `app.langwatch.ai/api/otel/v1/traces` | Bearer | unverified as of 2026-12-17: to verify; tier 2 smoke when secrets are set |
| `raindrop` | `api_key`, *project* | `api.raindrop.ai/v1/traces` | **traces only** (no logs, no gRPC); Bearer write key; `x-raindrop-project-id` picks the project (else the default Production one); **protobuf only** (Raindrop takes gzip with protobuf only); **32 MiB** body cap (split); `map: genai_1_37` by default ([docs](https://raindrop.ai/docs/sdk/opentelemetry)) | unverified as of 2026-12-17: docs read 16 Dec 2026; tier 2 smoke when secrets are set |
| `tracely` | `api_key` | `api.tracely-ai.com/v1/traces` | [Tracely](https://github.com/Jwuthri/Tracely-ai), agent traces into regression tests; self-hosted: `url: http://localhost:8000` (the API, not the `:3001` UI), `allow_private: true`; Bearer ingest key (`tk_…`); **traces only** (`/v1/logs` is 404); **16 MiB** body cap (split) | unverified as of 2026-12-19: read from its ingest code and docs; not run against it |
| `cetra` | `api_key`, *region* eu/us | `eu1.cetra.sh/v1/traces` | [cetra](https://github.com/cetra-ai/cetra), agent observability in one Rust binary; *region* is the cell in the key (`sk-cetra-eu1-…`); self-hosted: `url: http://127.0.0.1:8080`, `allow_private: true` (its main port; on OpenSpans' machine move its `:4318` and `:4317` with `CETRA_OTLP_HTTP_ADDR` and `CETRA_GRPC_ADDR`); Bearer `sk-cetra-…` key with the ingest scope; **traces only** (logs and metrics are answered and dropped); **10 MiB** body cap (split) | unverified as of 2026-12-20: the cloud hosts are not checked; self-hosted cetra 0.1.0 run by hand: traces stored at `:8080`, a wrong key refused |
| `uncoil` | `api_key` | `eu.cloud.uncoil.dev/api/otel/v1/traces` | [Uncoil](https://github.com/Uncoil-dev/Uncoil), agent failure analysis (EU; its US region is not offered yet); self-hosted: `url: http://host:3000`, `allow_private: true`; Bearer `uncoil_sk_live_…` key; **traces only** (logs and metrics are refused); **4 MiB** body cap (split) and 1,000 spans a request (the default batch is 512) | unverified as of 2026-12-19: read from its ingest code and docs; not run against it |
| `sentry` | `org_id`, `project_id`, `public_key` | `o{org_id}.ingest.sentry.io/api/{project_id}/integration/otlp/v1/traces` | `x-sentry-auth: sentry sentry_key=…` | unverified as of 2026-12-17: from memory of Sentry's docs; tier 2 smoke when secrets are set |

Every row's url, headers and path are asserted against a fake receiver by the test
`every_otlp_preset_speaks_on_the_wire`. Every preset's `verified`/`unverified` status in
`openspans presets` and in this table records the date it was verified or its docs were reviewed
(`2026-12-17`); tier 2 smoke jobs use a vendor account when its repository secrets are set
([integrations.md](integrations.md)).

**Raindrop** makes an AI Event of a span with `gen_ai.system` (which `genai_1_37` writes beside
`gen_ai.provider.name`), `gen_ai.response.model`, token counts and `gen_ai.input.messages` /
`gen_ai.output.messages`. A span that is no model call is still sent, as received. To send it model
calls only, give its route `when: {genai.provider: {exists: true}}`; `map: genai_only` would also
drop the 1.37 rewrite, since a destination takes one `map`.

```yaml
destinations:
  langfuse: {preset: langfuse, region: eu, public_key: "${env:LF_PK}", secret_key: "${secret:lf_sk}", required: true}
  datadog:  {preset: datadog_llmobs, site: datadoghq.eu, api_key: "${secret:dd}"}
  nr:       {preset: new_relic, region: eu, api_key: "${secret:nr}"}   # splits over 1 MB itself
  raindrop: {preset: raindrop, api_key: "${env:RAINDROP_WRITE_KEY}"}   # map: genai_1_37 unless set
  mine:     {kind: otlp, url: https://collector.internal:4318/v1/traces, encoding: json}
```

## `webhook`

```yaml
audit:
  kind: webhook
  url: https://audit.internal/llm
  method: POST             # or PUT
  format: canonical        # otlp_json (default) | canonical | untrace
  signing_secret: ${secret:audit_hmac}
  headers: {x-team: obs}
  tls: {client_cert: /etc/tls/c.pem, client_key: /etc/tls/k.pem, ca: /etc/tls/ca.pem}   # mTLS
```

One JSON body per batch. `canonical` is `{"spans": [...]}` with plain attribute objects, and each span also holds
`scope` (`name`, `version`, `attributes`, and `schema_url` and `dropped_attributes_count` when set),
`trace_state` and `flags`, and, only when set, `resource_schema_url` and the counts the SDK dropped
(`dropped_attributes_count`, `dropped_events_count`, `dropped_links_count`);
`untrace` groups by trace, `{"traces": [{"trace_id", "spans"}]}` (our reading of Untrace's shape,
not checked against Untrace). With `signing_secret` each request carries
`X-Router-Signature: t=<unix>,v1=<hex>`, the HMAC-SHA256 of `"<t>.<body>"` where `body` is the
bytes on the wire (after gzip when `gzip: true`); reject old `t`.
The mTLS option is covered by config tests (unreadable or bad PEM is refused at load) but **not by a
handshake test**.

### `slack`, `discord`, `pagerduty` (webhook presets)

One short message per span, meant for routes that match errors or costly calls:
`ERROR | chat | gpt-4o | 1.50s | $0.0312 | rate limited`.

```yaml
slack:     {preset: slack, url: "${secret:slack_hook}"}
discord:   {preset: discord, url: "${secret:discord_hook}"}
pager:     {preset: pagerduty, routing_key: "${secret:pd_key}"}   # Events API v2 trigger
```

They send no gzip. Each span is its own request, retried and counted on its own. Not checked
against the live services.

## `stdout` and `file`

```yaml
debug: {kind: stdout, format: pretty}      # or ndjson
trail: {kind: file, path: /var/log/router/spans.ndjson}
```

NDJSON lines are the canonical span (all attributes: it holds content unless a transform removed
it). **`file` is the only thing in the router that writes to disk**, appending where the operator
says. The file is mode 0600, including when it already existed, and a symlink at `path` is refused
(`O_NOFOLLOW`); a batch is written as one write of whole lines, off the async runtime, so a slow
disk or a full pipe slows only this destination. `stdout` writes span content to standard output
(the container log) and `file` writes it to disk; the router logs a warning at start for either.
Both suit `dead_letter`.

## `kafka`

```yaml
bus: {kind: kafka, brokers: "k1:9092,k2:9092", topic: llm-traces, format: otlp_proto, per: span}
```

Key is the trace id (a trace stays in one partition: `hash(trace id) mod partitions`), value OTLP
protobuf or `otlp_json`, a record per `span` or per `batch` (keyed by the first span's trace).
`max_message_bytes` (default 900000, under Kafka's 1 MB `message.max.bytes`) bounds each produce
call. With `per: span`, spans are grouped by partition (the same grouping the produce
uses, arrival order kept inside a group), then split by size: one produce, with an independent
retry and delivery count, per partition chunk, not per span. A partition's chunk that fails is
retried alone; chunks already acknowledged are not resent. Until the topic's partitions are
known (the first send) the batch is one piece. If partitions change between attempts, a retried
chunk's spans may move to another partition, but only that chunk's spans are resent. An acknowledged
call is never replayed by a later call's retry. A timeout after a broker write can still duplicate
records. With `per: batch` the batch is one record, so cap it with the destination's `batch`
settings. After a failed produce the partitions are looked up
again. The topic must exist. Every broker is resolved when the config loads and refused if any of its
addresses is private, loopback or link-local, unless `allow_private: true`. The brokers a cluster
advertises in its metadata are **not** re-checked and Kafka is outside the connect-time SSRF guard:
point `brokers` at a cluster you trust (or use `allow_private: true` deliberately). Pure Rust
(`rskafka`); no SASL yet. The record building is unit tested; there
is a broker in the smoke test (`integrations.md`): it consumes the topic.

## `nats`

```yaml
bus: {kind: nats, servers: "nats://n1:4222", subject: "llm.{service}.{operation}", token: "${secret:nats}"}
```

A message per span; `{service}`, `{operation}`, `{trace_id}` are put in, with anything but
letters, digits and `-` made `_`. Tested against a fake NATS server and a real one in the smoke test (a payload is OTLP protobuf). Core NATS only (no JetStream). Servers are resolved when the
config loads and refused if private, loopback or link-local, unless `allow_private: true`; with a
`token` every server must be `tls://` (also unless `allow_private`). Without `allow_private` the
client ignores the servers a cluster advertises (`connect_urls`), so it only talks to the ones
listed, but the client's own DNS lookup at connect is outside the router's SSRF guard.

`kafka` and `nats` are cargo features, on by default; build with `--no-default-features` for a slimmer binary without them.

## `clickhouse`

```yaml
ch: {kind: clickhouse, url: https://ch.internal:8443, database: default, table: otel_traces, user: default, password: "${secret:ch}"}
```

`INSERT INTO <db>.<table> FORMAT JSONEachRow`, a row per span, columns as the OpenTelemetry
collector's ClickHouse exporter names them. Create the table first:

```sql
CREATE TABLE otel_traces (
  Timestamp DateTime64(9), TraceId String, SpanId String, ParentSpanId String, TraceState String,
  SpanName LowCardinality(String), SpanKind LowCardinality(String), ServiceName LowCardinality(String),
  ResourceAttributes Map(LowCardinality(String), String), ScopeName String, ScopeVersion String,
  SpanAttributes Map(LowCardinality(String), String), Duration UInt64,
  StatusCode LowCardinality(String), StatusMessage String,
  `Events.Timestamp` Array(DateTime64(9)), `Events.Name` Array(LowCardinality(String)),
  `Events.Attributes` Array(Map(LowCardinality(String), String)),
  `Links.TraceId` Array(String), `Links.SpanId` Array(String), `Links.TraceState` Array(String),
  `Links.Attributes` Array(Map(LowCardinality(String), String))
) ENGINE = MergeTree PARTITION BY toDate(Timestamp) ORDER BY (ServiceName, SpanName, toDateTime(Timestamp));
```

Attribute values are strings. The smoke test runs this table against a real ClickHouse; the enum
spellings (`Server`, `Error`) follow the exporter from memory.

## `elasticsearch` and `opensearch`

```yaml
es: {kind: elasticsearch, url: https://es:9200, index: "llm-traces-{date}", api_key: "${secret:es}"}   # or user + password
```

`POST {url}/_bulk` of NDJSON, an `index` action then the canonical span (plus `@timestamp`).
`{date}` is the span's day, `YYYY.MM.DD`. A `_bulk` answers 200 even when some items fail; those
failures are **not seen** by the router. The smoke test runs both against real Elasticsearch 8 and
OpenSearch 2.

## `posthog`

```yaml
ph: {kind: posthog, host: https://eu.i.posthog.com, api_key: "${secret:phc}"}
```

`POST {host}/batch/` with `$ai_generation` events: `$ai_model`, `$ai_provider`, `$ai_input_tokens`,
`$ai_output_tokens`, `$ai_latency` (seconds), `$ai_trace_id`, `$ai_span_id`, `$ai_is_error`,
`$ai_total_cost_usd` when present, and `$ai_input` / `$ai_output_choices` when the span has
content (route through a `no_content` transform to leave it out). `distinct_id` is
`enduser.id` or `user.id`, else the trace id. **Field names are from memory of PostHog's LLM
analytics docs: unverified.**

## `s3`

```yaml
archive: {kind: s3, bucket: llm-traces, region: eu-west-1, prefix: router, access_key: "${secret:ak}", secret_key: "${secret:sk}", gzip: true}
r2:      {kind: s3, bucket: b, endpoint: https://<acct>.r2.cloudflarestorage.com, region: auto, access_key: ..., secret_key: ...}
```

One object per batch or coalesced roll-up, NDJSON of canonical spans, at
`{prefix}/{date}/{hour}/{batch_id}.ndjson` (`.gz` and `Content-Encoding: gzip` with `gzip: true`;
override with `key:`). A single-batch object keeps its delivery batch id on each retry, and
`{date}` and `{hour}` come from the batch (its first span's start), not the clock, so a retry
overwrites even across an hour. A roll-up's id is derived deterministically from its sorted member
batch keys, so retrying the same roll-up overwrites it; if retries regroup into a different set of
batches the new object has a different id (a duplicate rather than an overwrite). Empty, `.` and
`..` segments are dropped from the key. With `endpoint`, a path in it
(`https://gw.example.com/minio`) is part of every request and of what is signed. `region` and
`bucket` are put in the AWS host, so they are lowercase letters, digits, `.` and `-` only. SigV4
with static or temporary keys, hand written (tested against AWS's documented example); with
`endpoint` it is path-style (`path_style: false` makes it virtual-hosted), for MinIO, R2 and GCS's
interoperability API. It needs no feature flag: it adds no dependency. The smoke test runs it
against MinIO; not yet against AWS or R2. Credentials are one whole set, picked by `identity`
(default `auto`):
- `static`: `access_key` and `secret_key` (and optional `session_token`) from the config.
- `env`: AWS's `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY` (and optional `AWS_SESSION_TOKEN`).
- `web_identity` (IRSA): `token_file` (or `AWS_WEB_IDENTITY_TOKEN_FILE`) is exchanged with
  `AssumeRoleWithWebIdentity` at `sts_endpoint` (or `AWS_STS_ENDPOINT`), else
  `https://sts.{region}.amazonaws.com`. `role_arn` (or `AWS_ROLE_ARN`) is required; the session
  name is `openspans` (`AWS_ROLE_SESSION_NAME` is not read). `auto` picks this when
  `AWS_WEB_IDENTITY_TOKEN_FILE` or `token_file`/`role_arn` is set.
- `gke_metadata`: the GKE metadata server's bearer token (`Metadata-Flavor: Google`) is sent as
  `Authorization: Bearer` on each PUT (for a GCS XML API endpoint such as
  `https://storage.googleapis.com`). The URL is `metadata_url`, else `GCE_METADATA_HOST` /
  `GCE_METADATA_IP`, else `metadata.google.internal`; `auto` picks this when one of those variables
  or `GOOGLE_CLOUD_PROJECT` or `metadata_url` is set. The metadata endpoint is a private address,
  so it needs `allow_private: true` like any other private destination; note that also permits
  private or plain-HTTP S3 endpoints on that destination.
The two static sets are never mixed (a config `access_key` never takes the environment's token),
and a partial set is refused at load (empty environment variables do not select a set).
Web-identity and GKE tokens are fetched on first send and cached until 60 s before their expiry,
then refreshed once for concurrent sends; credential errors are logged without the token or secret.
The static environment is read at start and on reload.

Objects are coalesced in memory: concurrent delivery batches (`batch` controls a send's linger and
spans) roll up into one object until its NDJSON body reaches `object_max_bytes` (default 8 MiB) or
the oldest pending span has waited `object_max_age` (default 500 ms). Pending lines are admitted
under the limit: a batch that would cross `object_max_bytes` closes the current object first, and a
single batch already over the limit goes alone (a single flush also copies the body, and with
`gzip: true` the compressed body, so a flush briefly holds about 2–3× the object's size). The
PUT's answer settles every batch in the object, so `ack: delivered`, retries and `/metrics` still
count each span once. A waiter dropped while pending makes the coalescer close without its spans;
one dropped before a flush starts is filtered out, while one canceled after the PUT is in flight is
best effort. A single-batch object keeps its batch id (`{batch_id}`); a roll-up uses the
deterministic id above. The coalescer is per replica and in memory, so a restart loses what was
pending, as with every queue here.
