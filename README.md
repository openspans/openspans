<p align="center">
  <a href="https://openspans.com">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="docs/brand/openspans-lockup.svg">
      <img src="docs/brand/openspans-lockup-light.svg" alt="OpenSpans" width="320">
    </picture>
  </a>
  <br>
  by <a href="https://leader0.com">leader0</a>
</p>

<h3 align="center">Redact agent traces once, before any vendor sees them.</h3>

<p align="center">
  OpenSpans is an open-source router for AI agent traces. Every agent SDK redacts prompts its
  own way, and leaks keep turning up in their issue trackers. OpenSpans sits between your agents
  and your tools instead: your agents send their traces once, over OpenTelemetry, and it hashes
  emails and API keys or drops prompts per destination, keeps a full copy in your own S3 bucket
  if you want one, and sends Braintrust, Langfuse or Datadog only what each may see.
</p>

<p align="center">
  <a href="https://github.com/openspans/openspans/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/openspans/openspans/actions/workflows/ci.yml/badge.svg"></a>
  <a href="https://github.com/openspans/openspans/actions/workflows/integrations.yml"><img alt="Integrations" src="https://github.com/openspans/openspans/actions/workflows/integrations.yml/badge.svg"></a>
  <a href="https://github.com/openspans/openspans/releases"><img alt="Release" src="https://img.shields.io/github/v/release/openspans/openspans?color=2f86d6"></a>
  <a href="LICENSE"><img alt="License: Apache-2.0" src="https://img.shields.io/badge/license-Apache--2.0-2f86d6"></a>
</p>

<p align="center">
  <a href="https://openspans.com">Website</a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="#works-with">Integrations</a> ·
  <a href="#configure">Configure</a> ·
  <a href="#know-what-your-agents-cost">Costs</a> ·
  <a href="https://openspans.github.io/openspans/docs/">Docs</a>
</p>

---

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/brand/routing.svg">
    <img src="docs/brand/routing-light.svg" alt="Agents, SDKs and gateways send traces to OpenSpans, which routes all spans to Langfuse, production spans with PII hashed to Datadog, a 10% sample to Braintrust, errors to Slack, and prompt-free copies to S3 or Kafka" width="880">
  </picture>
</p>

## Why use it

Most teams end up with agent traces in three or four places: an eval tool, an APM, a log store,
maybe a Slack channel for failures. Each one wants a different slice of the data, and some of
them shouldn't see your users' prompts at all. Wiring a separate exporter into every agent for
each of them gets old fast. OpenSpans sits between your agents and those tools, so the rules
live in one YAML file instead.

- Keep your full trace history. Archive every span in S3 or Kafka while Braintrust gets errors
  and a 10% sample of whole sessions.
- Control what leaves your network. Hash emails and API keys, or drop prompts and completions,
  for one destination while your internal copy stays complete.
- Know what each call costs. Every SDK reports tokens its own way; OpenSpans reads them into one
  schema, prices each model call and can send your own store one record per call, ready to add
  up by team ([how](#know-what-your-agents-cost)).
- Turn real failures into evals. Route failed and slow calls to the tool where you build test
  cases for the next release.
- Keep an outage contained. Every destination has its own queue, so when Datadog stalls, traces
  keep flowing to S3 and Braintrust.

Adding a tool, running two side by side or dropping one is a config change. Your agents and
their exporters stay as they are.

There's little to run. It's a 28 MB distroless image with no database and no disk, and one core
redacts and delivers about 16,000 spans per second ([benchmarks](docs/performance.md)). If a
span gets dropped, Prometheus counts it.

### Why not the OpenTelemetry Collector?

You can do this with the Collector and a script. We set up the same five rules in both: a full
archive, secrets hashed for the eval tool, no prompts in monitoring, 10% of conversations to a second
tool, errors to Slack. Both got every rule right, and this is what it took:

| | OpenSpans | Collector |
|---|---|---|
| Config | 56 lines | 80 lines |
| Code of your own | none | a relay to Slack |
| Image to pull, compressed | 7 MB | 52 MB |

In the Collector you also write, and keep up to date, a regular expression for each kind of secret,
the list of attributes that hold no prompts, and the name each SDK gives a conversation. OpenSpans has
these built in for the common SDKs. [Run both on the same spans](examples/vs-collector) with one
`docker compose up`.

Keep the Collector for metrics, tail sampling or a queue on disk, which OpenSpans doesn't have. The two
work well together: let the Collector
[send your agents' traces on to OpenSpans](docs/sources.md#opentelemetry-collector).

## Quick start

To see what your agent actually sends (calls, cost, and which fields carry prompts or personal
data), run this, point the agent at `http://127.0.0.1:4318` and press Ctrl-C:

```bash
npx openspans doctor     # or: uvx openspans doctor
```

To see it working with Jaeger, Arize Phoenix and an OpenTelemetry Collector as destinations,
plus a load generator sending traces:

```bash
mkdir openspans-demo && cd openspans-demo
curl -fsSLO https://raw.githubusercontent.com/openspans/openspans/main/deploy/compose/demo/docker-compose.yml
docker compose up
```

To put it in front of your own backend, tell it where traces go (any OTLP/HTTP endpoint, as
`name=url`, comma separated) and give it a key your senders must present:

```bash
export OPENSPANS_KEY=$(openssl rand -hex 32)
docker run --rm -p 4318:4318 -p 4317:4317 -p 8888:8888 -p 9464:9464 \
  --add-host=host.docker.internal:host-gateway \
  -e OPENSPANS_DESTINATIONS=collector=http://host.docker.internal:4319 \
  -e OPENSPANS_KEY \
  get.openspans.com/openspans/openspans:1.3.0
```

It won't start without a key, so you can't end up running an open relay by accident. Point your
exporter at it, with the key, and watch the delivered count go up:

```bash
export OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318   # gRPC: :4317
export OTEL_EXPORTER_OTLP_HEADERS="authorization=Bearer%20$OPENSPANS_KEY"
curl -s localhost:9464/metrics | grep router_spans_total   # outcome="delivered" counts up
```

To send to a real tool, write a small config file. This one sends every span to Langfuse and
keeps a compressed copy of everything in your own S3 bucket:

```yaml
# openspans.yaml
destinations:
  langfuse:
    preset: langfuse
    region: eu                        # or us
    public_key: ${env:LANGFUSE_PUBLIC_KEY}
    secret_key: ${env:LANGFUSE_SECRET_KEY}
    map: langfuse                     # rewrite spans into what Langfuse reads
  archive:
    kind: s3
    bucket: my-agent-traces
    region: eu-west-1                 # AWS credentials from the environment, IRSA or GKE
    gzip: true

routing:
  default:
    to: [langfuse, archive]
```

```bash
docker run --rm -p 4318:4318 -p 4317:4317 -p 9464:9464 \
  -v "$PWD/openspans.yaml:/etc/openspans/config.yaml:ro" \
  -e OPENSPANS_KEY -e LANGFUSE_PUBLIC_KEY -e LANGFUSE_SECRET_KEY \
  -e AWS_ACCESS_KEY_ID -e AWS_SECRET_ACCESS_KEY \
  get.openspans.com/openspans/openspans:1.3.0
```

From there, [Configure](#configure) shows routing, sampling and redaction.

No Docker? `npx openspans` and `uvx openspans` run the same binary on Linux and macOS. It is also on
every [release](https://github.com/openspans/openspans/releases), or you can build it:
`cargo install --git https://github.com/openspans/openspans openspans`.

## Connect your agent

Anything that exports OpenTelemetry can send to OpenSpans. Point the exporter at the router and
pass the key:

```bash
export OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318
export OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf
export OTEL_EXPORTER_OTLP_HEADERS="authorization=Bearer%20$OPENSPANS_KEY"
```

Most tools also need a flag before they include prompts and responses. For Claude Code:

```bash
export CLAUDE_CODE_ENABLE_TELEMETRY=1
export CLAUDE_CODE_ENHANCED_TELEMETRY_BETA=1 OTEL_TRACES_EXPORTER=otlp
export OTEL_LOG_USER_PROMPTS=1    # your prompts
export OTEL_LOG_TOOL_DETAILS=1    # what each tool was asked to do
claude
```

[docs/sources.md](docs/sources.md) has the settings for every tool below, including
[Codex CLI](docs/sources.md#codex-cli), the
[OpenAI Agents SDK](docs/sources.md#openai-agents-sdk-python),
[LangChain](docs/sources.md#langsmith--langchain), the
[Vercel AI SDK](docs/sources.md#vercel-ai-sdk) and the
[LiteLLM proxy](docs/sources.md#litellm-proxy).

## Works with

It has vendor presets and 11 sink kinds. `openspans presets` lists the presets, and
[docs/destinations.md](docs/destinations.md) has the fields and caveats for each.

- LLM observability and evals: Langfuse, Braintrust, LangSmith, Arize Phoenix, Arize AX, Opik, Weights & Biases Weave, MLflow, Pydantic Logfire, Traceloop, Laminar, LangWatch, Raindrop, cetra
- APM and tracing: Datadog (APM and LLM Observability), Honeycomb, Grafana Cloud, Tempo, Jaeger, Magpie, ClawMetry, New Relic, Dynatrace, SigNoz, ClickStack, Elastic, Splunk, Axiom, Sentry, any OTLP endpoint or Collector
- Alerts: Slack, Discord, PagerDuty, signed webhooks
- Data: Kafka, NATS, S3 (and R2, MinIO), ClickHouse, Elasticsearch, OpenSearch, PostHog, stdout, file

It receives anything that speaks OTLP (HTTP or gRPC, traces and logs), plus JSON logs from
gateways. [docs/sources.md](docs/sources.md) has setup steps for each of these:

- SDKs and frameworks: OpenTelemetry GenAI, OpenLLMetry, OpenInference, Langfuse SDK, LangChain / LangSmith, Logfire and Pydantic AI, LlamaIndex, OpenAI Agents SDK, Vercel AI SDK, Mastra, Microsoft Agent Framework, Spring AI, Strands, Google ADK, smolagents, Haystack
- Coding agents: Claude Code, Claude Agent SDK, Codex CLI, Gemini CLI, GitHub Copilot CLI, VS Code Copilot, Goose, OpenHands, OpenCode, Pi, Pi Durable, Qwen Code
- Gateways: LiteLLM, Kong AI Gateway, Envoy AI Gateway, agentgateway, Bifrost, OpenRouter Broadcast, Apache APISIX, any JSON log
- Platforms and pipelines: n8n, Dify, Langflow, Flowise, OpenTelemetry Collector, Grafana Alloy, Fluent Bit, Vector, Logstash

Thirteen of the destinations run for real in CI every night, each in its own container, and the
smoke test checks that the trace arrived in each one ([docs/integrations.md](docs/integrations.md)).

## Configure

Once you're past a first try, use a config file. This one sends everything to Langfuse, sends
production spans to Datadog with PII hashed, and posts errors to Slack
([`examples/pii-and-alerts.yaml`](examples/pii-and-alerts.yaml)):

```yaml
destinations:
  langfuse:
    preset: langfuse
    region: eu
    public_key: ${env:LANGFUSE_PUBLIC_KEY}     # secrets are references, never literals
    secret_key: ${env:LANGFUSE_SECRET_KEY}
    map: langfuse                              # rewrite spans into what Langfuse reads
  datadog:
    preset: datadog_llmobs
    api_key: ${env:DD_API_KEY}
    map: genai_1_37
  slack:
    preset: slack                              # one short message per span
    url: ${env:SLACK_WEBHOOK}

transforms:
  pii:
    redact:
      patterns: [email, phone, credit_card, ssn, api_key, jwt, private_key, secret, url_password]
      with: hash                               # stable hashes keep joins working
      key: ${env:PII_KEY}
    user_identity: drop

routing:
  routes:
    - {name: langfuse-all,     when: {},                           to: [langfuse]}
    - {name: datadog-redacted, when: {environment: production}, transforms: [pii], to: [datadog]}
    - {name: errors-to-slack,  when: {status: error},              to: [slack]}
```

```bash
openspans check --config examples/pii-and-alerts.yaml --probe   # validate, and ping each destination
openspans test  --config examples/pii-and-alerts.yaml span.json # what each destination would get
openspans run   --config examples/pii-and-alerts.yaml
```

`check` and `test` need the referenced variables set, though any values will do. A span goes to
every route it matches, and spans that match none go to `routing.default`. There are more
configs in [`examples/`](examples/), and the full reference is in [docs/routing.md](docs/routing.md).

## Know what your agents cost

Every SDK reports tokens its own way: `gen_ai.usage.input_tokens`, `llm.token_count.prompt`,
`ai.usage.promptTokens`, Langfuse's `usage_details`. OpenSpans reads them into one view
(`genai.input_tokens`, `genai.output_tokens`, `genai.cost_usd`) and prices calls that state no cost
from a table of about 90 models, with your own prices on top. This config sends your own store one
record per model call, with its model, tokens and cost and nothing else, ready to add up:

```yaml
destinations:
  usage:
    kind: s3                          # or clickhouse
    bucket: agent-usage
    region: eu-west-1
    map: genai_1_37                   # the same gen_ai.* names, whichever SDK sent the span

transforms:
  usage_only:
    include_only: [gen_ai.request.model, gen_ai.response.model, gen_ai.usage.*,
                   ai.model.id, ai.usage.*, llm.model_name, llm.token_count.*,
                   langfuse.observation.model.name, langfuse.observation.usage_details,
                   langfuse.observation.cost_details]
    redact: {content: drop}           # and a failed call's error message
    enrich: {cost: true}              # the price, where the span states none

routing:
  routes:
    - name: usage
      when:
        genai.operation: {in: [chat, text_completion, embeddings]}  # not agent or tool spans
        not: {name: {regex: '^ai\.\w+$'}}  # the Vercel AI SDK repeats usage on its outer ai.* span
      transforms: [usage_only]
      to: [usage]
```

The `when` keeps parent spans out, so a call is counted once. `include_only` is an allowlist, so
prompts, tool arguments and event text stay out, and `content: drop` clears a failed call's error
message, so what remains is the model, its tokens and the cost.
Before you rely on the totals:

- The table holds list prices. Cached tokens get the cache price, but batch, priority and regional
  rates and long-prompt surcharges are not modelled. A model missing from the table gets no cost
  and drops out of the sum. Check [the price table](docs/routing.md#the-price-table) and override
  what differs.
- Claude Code is priced from its traces, cache reads included ([setup](docs/sources.md)). Codex CLI
  sends only log records and Pi's exporter no token counts, so neither is priced yet, and Gemini CLI
  is untested ([planned](docs/PLAN.md)).
- To split spend by team, give each team its own ingest key (`ingest.auth`). Each record then
  carries the key's tenant as `router.tenant` on its resource.

[The walkthrough on openspans.com](https://openspans.com/learn/track-agent-costs) runs six spans
from three SDKs through this config and shows which ones count.

The router adds cost up only where a feature needs it, such as a route's daily `budget`: in memory,
per replica, until a restart. Planned for [OpenSpans Cloud](https://openspans.com/cloud) (early
access): a durable ledger of spend by team, user and model over months, team budgets with alerts,
and a monthly export for finance. A self-hosted router would send it the copy above.

## Features

- Routing on model, provider, cost, latency, status, tags, tenant, environment or any attribute.
  It reads the GenAI, OpenInference, OpenLLMetry, Langfuse, Vercel AI and Logfire conventions.
- Sampling per route by rate, by session, by reservoir or adaptively, with A/B splits and a daily
  cost budget.
- Per-destination transforms. Redact PII (email, phone, card, SSN, IBAN, IP, API keys, JWT) by
  masking, hashing or removing it, drop prompts and completions, encrypt fields, add cost,
  rename, set or delete attributes, and map spans into the dialect a destination reads.
- Delivery with a queue per destination, batching, retries that respect `Retry-After`, circuit
  breakers, failover, dead letters and request splitting to fit vendor limits. A dead destination
  doesn't slow the others. With `ack: delivered`, your exporter gets its 200 only once the
  destinations you mark `required` have the spans.
- Ingest over OTLP/HTTP (protobuf or JSON, every common compression) and OTLP/gRPC, plus gateway
  JSON logs, with per-tenant keys (or one `OPENSPANS_KEY` from the environment), rate limits and
  CIDR allow-lists.
- Prometheus metrics for every outcome, health checks, an admin API, graceful drain and an SSRF
  guard on every destination. Hot reload keeps the running config if the new one is bad.

## Deploy

[![Deploy to Render](https://render.com/images/deploy-to-render-button.svg)](https://render.com/deploy?repo=https://github.com/openspans/openspans)
[![Run on Google Cloud](https://deploy.cloud.run/button.svg)](https://deploy.cloud.run/?git_repo=https://github.com/openspans/openspans&dir=deploy/cloudrun)

The buttons run the quick start from the released image. They ask where to send traces and
generate the ingest key for you. They take OTLP/HTTP only; the key, the URL and the limits are
described in [docs/operations.md](docs/operations.md#one-click-deploys).

| How | |
|---|---|
| Render, Cloud Run | The buttons above ([`render.yaml`](render.yaml), [`deploy/cloudrun/app.json`](deploy/cloudrun/app.json)) |
| Docker | `get.openspans.com/openspans/openspans`, config at `/etc/openspans/config.yaml` |
| Kubernetes | `kubectl apply -k deploy/k8s`: Deployment, Service, HPA, PDB, NetworkPolicy |
| Helm | `helm install openspans oci://ghcr.io/openspans/charts/openspans` |
| Binary | `npx openspans` or `uvx openspans`, or a download from the [release](https://github.com/openspans/openspans/releases): Linux (static) and macOS, x86_64 and arm64 |
| Hosted | [OpenSpans Cloud](https://openspans.com/cloud) runs the same router for you, in the EU or the US (you choose) or in your own cloud account, with a durable trace archive and replay (early access); spend by team, user and model is planned |

Ports: `4318` OTLP/HTTP, `4317` OTLP/gRPC, `8888` admin and health, `9464` metrics. Secrets come
from `${env:NAME}`, `${file:/path}` or `${secret:name}` (a mounted Kubernetes Secret, for
example). Production notes, auth and the full list of metrics are in
[docs/operations.md](docs/operations.md).

## Running it in production

Most teams run it as a shared service that every agent sends to. The Kubernetes manifests and the
Helm chart deploy it that way, as a Deployment behind a Service with an autoscaler. It keeps no
state, so you scale it by adding replicas behind a load balancer. Running one next to each agent
host, on localhost, works too.

- The router speaks plain HTTP and gRPC. When exporters reach it over a network, put something in
  front that terminates TLS: a load balancer, an ingress or a reverse proxy. Render and Cloud Run
  do this for you.
- Require a key from senders (`OPENSPANS_KEY` or `ingest.auth`). With a config file, ingest auth
  is off until you set one.
- Keep the admin port (8888) and the metrics port (9464) off public networks. Away from loopback,
  the admin API refuses requests unless you set `server.admin_token`.
- Queues can hold up to `limits.memory_bytes`, 512 MiB by default, while a destination is down.
  Give each replica about 1 GiB of memory, or lower the limit.
- Sampling by `rate` or `per_session` is worked out from the trace or conversation id, with no
  shared state, so every replica keeps or drops the same conversation. You can add replicas
  without splitting sessions. `reservoir`, `adaptive` and the daily cost budget count per replica,
  so N replicas keep up to N times the configured amount.

[docs/operations.md](docs/operations.md) covers auth, limits, health checks, reload and every
metric.

## Delivery guarantees

The router keeps no state. Spans sit in bounded memory queues between arriving and being sent,
so there's nothing to back up or migrate, and scaling means running more processes. The
trade-offs:

- A restart loses whatever is queued. On `SIGTERM` it drains first and counts anything left over.
- When a queue or the memory cap fills up, it drops spans according to your policy or answers
  429 so the exporter backs off, and `/readyz` turns false.
- Every span a route names ends in exactly one outcome of `router_spans_total`: `delivered`,
  `sampled_out`, `filtered`, `dropped_overflow`, `dropped_4xx`, `dropped_retries`,
  `dropped_shutdown`, `dead_lettered` or `failed_over`. You can always see where a span went.
- If you need replay, add a durable sink (`kafka` or `s3`) next to your other destinations, or
  use OpenSpans Cloud, which keeps an archive you can replay into a new tool.

## FAQ

**Does it replace Langfuse, Braintrust or Datadog?** No, it feeds them. You keep the tools you
like and decide what each one receives, for example a full copy in S3 and a sample for the eval
team.

**How is this different from the OpenTelemetry Collector?** See
[Why not the OpenTelemetry Collector?](#why-not-the-opentelemetry-collector) above.

**What happens when a destination is down?** Its own queue fills and retries while the other
routes carry on. Queues live in memory, so a restart can lose spans that were still waiting.

**Do I have to change my instrumentation?** No. Anything that exports OTLP works once you change
the endpoint. Gateways that only write JSON logs (LiteLLM, Kong, OpenRouter) work too.

**Is it free?** Yes, the router is Apache-2.0 and you can run it anywhere.
[OpenSpans Cloud](https://openspans.com/cloud) is the paid option if you want managed routing,
storage and replay, with spend by team, user and model planned. The line between them: what fits
in one router's bounded memory stays here, under Apache-2.0; what needs durable or fleet-wide
storage is Cloud.

**Does it send data anywhere else?** No. It collects no usage data and doesn't check for updates.
(The install commands pull the image through `get.openspans.com`, a Scarf address that redirects to
`ghcr.io/openspans/openspans` and tells us which companies download it, without personal data. Pull
`ghcr.io/openspans/openspans` directly if you'd rather not be counted.) It only connects to the
destinations you configure, plus the cloud credential endpoints an S3 destination uses for workload
identity (AWS STS or the GKE metadata server).

**Coming from untrace?** Its rules translate to OpenSpans one for one; see the
[table](docs/routing.md#coming-from-untrace).

**Is it production ready?** 1.0.0 was the first stable release, and the [changelog](CHANGELOG.md)
lists what each one since has changed. CI runs unit, property, acceptance, end-to-end and
per-integration tests, fuzz targets and a dependency audit. Releases follow [semantic
versioning](https://semver.org/): a breaking change to the config format, the CLI, environment
variables or metric names only comes in a new major version, and the changelog marks it. Read
[delivery guarantees](#delivery-guarantees) for what running without state means for you.

## Documentation

The docs site is at [openspans.github.io/openspans](https://openspans.github.io/openspans/docs/).
It's built from the pages below and [`site/`](site/):

[Sources](docs/sources.md) · [Routing, sampling and transforms](docs/routing.md) ·
[Destinations](docs/destinations.md) · [Operations](docs/operations.md) ·
[Performance](docs/performance.md) · [Integration tests](docs/integrations.md) ·
[Releasing](docs/release.md) · [Changelog](CHANGELOG.md) · [Security](SECURITY.md)

## Contributing

Issues and pull requests are welcome; [CONTRIBUTING.md](CONTRIBUTING.md) explains how to get
started. If a destination you need is missing,
[open an issue](https://github.com/openspans/openspans/issues/new) naming it. Most are a preset of
a few lines. And if OpenSpans saved you from re-instrumenting your agents, a star helps other
people find it.

OpenSpans is made by the team behind [leader0](https://leader0.com) and licensed under
[Apache-2.0](LICENSE). Brand assets are in [docs/brand](docs/brand).
