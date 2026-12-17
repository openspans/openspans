<p align="center">
  <a href="https://openspans.com">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="docs/brand/openspans-lockup.svg">
      <img src="docs/brand/openspans-lockup-light.svg" alt="OpenSpans" width="320">
    </picture>
  </a>
</p>

<h3 align="center">Send every agent trace once. Route it everywhere.</h3>

<p align="center">
  The open-source router for LLM and agent traces. Point your OpenTelemetry exporter at OpenSpans,
  and every span reaches Langfuse, Braintrust, Datadog, LangSmith and 40+ other destinations at
  the same time, redacted and reshaped for each. One binary, no database.
</p>

<p align="center">
  <a href="https://github.com/openspans/openspans/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/openspans/openspans/actions/workflows/ci.yml/badge.svg"></a>
  <a href="https://github.com/openspans/openspans/actions/workflows/integrations.yml"><img alt="Integrations" src="https://github.com/openspans/openspans/actions/workflows/integrations.yml/badge.svg"></a>
  <a href="https://github.com/openspans/openspans/releases"><img alt="Release" src="https://img.shields.io/github/v/release/openspans/openspans?color=2f86d6"></a>
  <a href="LICENSE"><img alt="License: Apache-2.0" src="https://img.shields.io/badge/license-Apache--2.0-2f86d6"></a>
</p>

<p align="center">
  <a href="https://openspans.com"><b>Website</b></a> ·
  <a href="#quick-start"><b>Quick start</b></a> ·
  <a href="#works-with"><b>Integrations</b></a> ·
  <a href="#configure"><b>Configure</b></a> ·
  <a href="docs/"><b>Docs</b></a>
</p>

---

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/brand/routing.svg">
    <img src="docs/brand/routing-light.svg" alt="Agents, SDKs and gateways send traces to OpenSpans, which routes all spans to Langfuse, production spans with PII hashed to Datadog, a 10% sample to Braintrust, errors to Slack, and prompt-free copies to S3 or Kafka" width="880">
  </picture>
</p>

## Why OpenSpans

- **Instrument once, keep your options open.** Try a new eval or observability tool, run two side
  by side, or move off one, by editing a YAML file. Your agents' code and exporters stay as they are.
- **Each team gets the view it needs.** Engineering keeps traces in its APM, the ML team gets
  sampled sessions in its eval tool, security gets a prompt-free archive, on-call gets errors in
  Slack. Every destination receives its own copy of each span.
- **Privacy per destination.** Hash emails, keys and card numbers, or drop prompts entirely,
  before a span leaves for a third party. The internal copy can stay whole.
- **Pay for what each tool needs.** Sample, filter and trim per destination, so the tools that bill
  per event or per gigabyte bill you only for the spans you send them.
- **Nothing to operate.** A 28 MB distroless image, no database, no disk. One core redacts and
  delivers about 16,000 spans per second ([benchmarks](docs/performance.md)). Every dropped span is
  counted in Prometheus.

## Quick start

**See it work in one command**, with Jaeger, Arize Phoenix and an OpenTelemetry Collector as
destinations and a load generator sending traces:

```bash
git clone https://github.com/openspans/openspans && cd openspans/deploy/compose/demo
docker compose up --build
```

**Or put it in front of your own backend.** Run it, naming where traces go (any OTLP/HTTP endpoint,
`name=url`, comma separated) and the key your senders must hold:

```bash
export OPENSPANS_KEY=$(openssl rand -hex 32)
docker run --rm -p 4318:4318 -p 4317:4317 -p 8888:8888 -p 9464:9464 \
  --add-host=host.docker.internal:host-gateway \
  -e OPENSPANS_DESTINATIONS=collector=http://host.docker.internal:4319 \
  -e OPENSPANS_KEY \
  ghcr.io/openspans/openspans:1.0.0
```

Without a key it refuses to start, so it is never an open relay. Point your exporter at it, with
the key, and watch spans arrive:

```bash
export OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318   # gRPC: :4317
export OTEL_EXPORTER_OTLP_HEADERS="authorization=Bearer%20$OPENSPANS_KEY"
curl -s localhost:9464/metrics | grep router_spans_total   # outcome="delivered" counts up
```

No Docker? Take a static binary (Linux x86_64 or arm64) from the
[releases](https://github.com/openspans/openspans/releases), or
`cargo install --git https://github.com/openspans/openspans openspans`.

## Works with

**Sends to** 31 presets and 11 sink kinds. `openspans presets` prints them; fields and caveats are in
[docs/destinations.md](docs/destinations.md).

- **LLM observability and evals:** Langfuse, Braintrust, LangSmith, Arize Phoenix, Arize AX, Opik, Weights & Biases Weave, MLflow, Pydantic Logfire, Traceloop, Laminar, LangWatch, Raindrop
- **APM and tracing:** Datadog (APM and LLM Observability), Honeycomb, Grafana Cloud, Tempo, Jaeger, New Relic, Dynatrace, SigNoz, ClickStack, Elastic, Splunk, Axiom, Sentry, any OTLP endpoint or Collector
- **Alerts:** Slack, Discord, PagerDuty, signed webhooks
- **Data:** Kafka, NATS, S3 (and R2, MinIO), ClickHouse, Elasticsearch, OpenSearch, PostHog, stdout, file

**Receives from** anything that speaks OTLP (HTTP or gRPC, traces and logs), and gateway JSON logs.
Setup for each is in [docs/sources.md](docs/sources.md):

- **SDKs and frameworks:** OpenTelemetry GenAI, OpenLLMetry, OpenInference, Langfuse SDK, LangChain / LangSmith, Logfire and Pydantic AI, LlamaIndex, OpenAI Agents SDK, Vercel AI SDK, Mastra, Microsoft Agent Framework, Spring AI, Strands, Google ADK, smolagents, Haystack
- **Coding agents:** Claude Code, Claude Agent SDK, Codex CLI, Gemini CLI, GitHub Copilot CLI, VS Code Copilot, Goose, OpenHands, OpenCode, Pi, Pi Durable, Qwen Code
- **Gateways:** LiteLLM, Kong AI Gateway, Envoy AI Gateway, agentgateway, Bifrost, OpenRouter Broadcast, Apache APISIX, any JSON log
- **Platforms and pipelines:** n8n, Dify, Langflow, Flowise, OpenTelemetry Collector, Grafana Alloy, Fluent Bit, Vector, Logstash

Thirteen of the destinations run for real in CI every night, each in its own container, and the
smoke test checks that the trace landed in each ([docs/integrations.md](docs/integrations.md)).

## Configure

Past a first try, use a file. This one sends everything to Langfuse, sends production spans to
Datadog with PII hashed, and posts errors to Slack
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
      patterns: [email, phone, credit_card, ssn, api_key, jwt]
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

(`check` and `test` need the referenced variables set; any values will do.) A span goes to every
route it matches; spans matching none go to `routing.default`. More in [`examples/`](examples/) and
[docs/routing.md](docs/routing.md).

## Features

- **Route** on model, provider, cost, latency, status, tags, tenant, environment or any attribute,
  across the GenAI, OpenInference, OpenLLMetry, Langfuse, Vercel AI and Logfire conventions.
- **Sample** per route: rate, per session, reservoir, adaptive, A/B splits, a daily cost budget.
- **Transform** per destination: redact PII (email, phone, card, SSN, IBAN, IP, API keys, JWT) by
  mask, hash or remove; drop prompts and completions; encrypt fields; enrich with cost; rename,
  set and delete attributes; map spans into the dialect a destination reads.
- **Deliver** reliably: per-destination queues, batching, retries with `Retry-After`, circuit
  breakers, failover and dead letters, request splitting to fit vendor limits. A dead destination
  never slows the others. `ack: delivered` holds your exporter's 200 until the destinations you
  mark `required` have the spans.
- **Ingest** OTLP/HTTP (protobuf or JSON, every common compression) and OTLP/gRPC, plus gateway
  JSON logs, with per-tenant keys (or one `OPENSPANS_KEY` from the environment), rate limits and
  CIDR allow-lists.
- **Operate**: Prometheus metrics for every outcome, health checks, an admin API, hot reload where
  a bad config never replaces a good one, graceful drain, an SSRF guard on every destination.

## Deploy

[![Deploy to Render](https://render.com/images/deploy-to-render-button.svg)](https://render.com/deploy?repo=https://github.com/openspans/openspans)
[![Run on Google Cloud](https://deploy.cloud.run/button.svg)](https://deploy.cloud.run/?git_repo=https://github.com/openspans/openspans&dir=deploy/cloudrun)

The buttons run the quick start from the released image: they ask where to send traces and
generate the ingest key. OTLP/HTTP only; the key, the URL and the limits are in
[docs/operations.md](docs/operations.md#one-click-deploys).

| How | |
|---|---|
| Render, Cloud Run | The buttons above ([`render.yaml`](render.yaml), [`deploy/cloudrun/app.json`](deploy/cloudrun/app.json)) |
| Docker | `ghcr.io/openspans/openspans`, config at `/etc/openspans/config.yaml` |
| Kubernetes | `kubectl apply -k deploy/k8s`: Deployment, Service, HPA, PDB, NetworkPolicy |
| Helm | `helm install openspans oci://ghcr.io/openspans/charts/openspans` |
| Binary | Static Linux builds for x86_64 and arm64 on every [release](https://github.com/openspans/openspans/releases) |
| Hosted | Not running it yourself? [OpenSpans Cloud](https://openspans.com/cloud) runs it for you in the EU or in your own cloud account, with a durable trace archive and replay (early access) |

Ports: `4318` OTLP/HTTP, `4317` OTLP/gRPC, `8888` admin and health, `9464` metrics. Secrets come
from `${env:NAME}`, `${file:/path}` or `${secret:name}` (a mounted Kubernetes Secret, say).
Production notes, auth and every metric are in [docs/operations.md](docs/operations.md).

## Delivery guarantees

OpenSpans is **stateless on purpose**: spans live in bounded memory queues between arriving and
being sent, so there is nothing to back up, migrate or scale but the process.

- A restart loses what is queued; `SIGTERM` drains first, and whatever is left is counted.
- Past a queue or the memory cap, it drops by your policy or pushes back with 429, and `/readyz`
  goes false.
- **Every span a route names ends in exactly one outcome** of `router_spans_total`: `delivered`,
  `sampled_out`, `filtered`, `dropped_overflow`, `dropped_4xx`, `dropped_retries`,
  `dropped_shutdown`, `dead_lettered` or `failed_over`. Nothing disappears silently.
- Need replay? Route to a durable sink (`kafka`, `s3`) alongside your tools.

## FAQ

**How is this different from the OpenTelemetry Collector?** The Collector is a general-purpose
pipeline. OpenSpans is built for LLM traces: presets for 31 vendors with their auth and endpoints,
routing on model, cost and session, PII patterns, and mappings into the conventions each LLM tool
reads. They work well together: Collector in front, OpenSpans behind it, or the reverse.

**Do I have to change my instrumentation?** No. Anything that exports OTLP works; change the
endpoint. Gateways that only write JSON logs (LiteLLM, Kong, OpenRouter) work too.

**Coming from untrace?** Its rules map onto OpenSpans one to one: see the
[table](docs/routing.md#coming-from-untrace).

**Is it production ready?** 1.0.0 is the current release; what changed since 0.1 is in the
[changelog](CHANGELOG.md). It ships with unit, property, acceptance, end-to-end and
per-integration tests, fuzz targets and a dependency audit in CI. Read
[delivery guarantees](#delivery-guarantees) for what stateless means for you.

## Documentation

Read them on the docs site, **[openspans.github.io/openspans](https://openspans.github.io/openspans/docs/)**,
built from the pages below and [`site/`](site/):

[Sources](docs/sources.md) · [Routing, sampling and transforms](docs/routing.md) ·
[Destinations](docs/destinations.md) · [Operations](docs/operations.md) ·
[Performance](docs/performance.md) · [Integration tests](docs/integrations.md) ·
[Releasing](docs/release.md) · [Changelog](CHANGELOG.md) · [Security](SECURITY.md)

## Contributing

Issues and pull requests are welcome: start with [CONTRIBUTING.md](CONTRIBUTING.md). Missing a
destination? [Open an issue](https://github.com/openspans/openspans/issues/new) naming it; most
are a preset of a few lines. If OpenSpans saves you a re-instrumentation, a star helps others find it.

Built by [Aperiodic](https://aperiodic.io). Licensed under [Apache-2.0](LICENSE). Brand assets
are in [docs/brand](docs/brand).
