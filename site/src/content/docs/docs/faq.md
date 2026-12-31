---
title: FAQ
description: Common questions about OpenSpans - the OpenTelemetry Collector, instrumentation changes, durability, cost, licensing and what is not built yet.
---

## How is this different from the OpenTelemetry Collector?

The Collector moves any telemetry. OpenSpans is built for LLM and agent traces: it knows what common
secrets look like, where the main SDKs keep prompts and conversation ids, and what a call cost, and
it has presets for vendors' endpoints and auth. In the Collector you write and maintain those parts
yourself. The same five rules took 56 lines of config in OpenSpans, and 80 lines plus a script for
Slack in the Collector; [run both](https://github.com/openspans/openspans/tree/main/examples/vs-collector)
on the same spans to compare.

Keep the Collector if you need metrics, tail sampling or a queue on disk. It can send your agents'
traces on to OpenSpans: see [Telemetry pipelines](/docs/sources/pipelines/).

## Do I have to change my instrumentation?

No. Anything that exports OTLP works: change the endpoint. Gateways that only write JSON logs
(LiteLLM, Kong, OpenRouter) work too. See [Send traces from your tools](/docs/guides/send-traces/).

## Which tools can it send to?

It has presets for Langfuse, Braintrust, LangSmith, Arize Phoenix and AX, Opik, Weave, MLflow,
Logfire, Traceloop, Laminar, LangWatch, Raindrop, cetra, Datadog APM and LLM Observability,
Honeycomb, Grafana Cloud, Tempo, Jaeger, Magpie, ClawMetry, New Relic, Dynatrace, SigNoz,
ClickStack, Elastic, Splunk, Axiom, Sentry, any OpenTelemetry Collector, Slack, Discord and
PagerDuty, and 11 kinds of its own (`otlp`, `webhook`, `stdout`, `file`, `kafka`, `nats`,
`clickhouse`, `elasticsearch`, `opensearch`, `posthog`, `s3`). Any OTLP/HTTP endpoint works without
a preset. `openspans presets` lists them.

## What happens to spans if OpenSpans restarts?

What is queued is lost, unless the restart is graceful: `SIGTERM` drains the queues first, for up
to `shutdown.drain`, and counts what it could not send. If you need replay, also route to `kafka` or
`s3`. See [Guarantees](/docs/concepts/guarantees/).

## Does it slow my app down?

Exporters send in the background, and with the default `ack: received` the router answers as soon
as spans are queued. A slow destination never slows ingest; past the memory cap the router answers
429 and the exporter retries later. One core redacts and delivers about 16,000 spans per second in
the project's benchmark; see [Performance](/docs/operations/performance/) to measure your own.

## Does it store my prompts?

No. Spans live only in memory until they are delivered. Nothing is written to disk unless you add
a `file` destination. To keep prompts away from a third party, drop them for that destination with
`redact: {content: drop}`. It keeps only names known not to hold content, so a field it has never
heard of goes too.

## Can I send a vendor's key from the exporter instead of the router?

Yes: list the header in `ingest.passthrough_headers`. See
[Send traces from your tools](/docs/guides/send-traces/#keep-vendor-keys-at-the-exporter).

## Can several teams share one router?

Yes: give each team a key with its own tenant, environment, rate limit and allowed addresses, and
route on `tenant`. See [Authenticate senders](/docs/guides/auth/#a-key-per-team).

## I'm coming from untrace

Its rules map onto OpenSpans one to one: see the
[table](/docs/reference/routing/#coming-from-untrace). The `untrace` JSON log format is received at
`/ingest/untrace`, and the `webhook` destination can send untrace's shape (`format: untrace`).

## What is not built yet?

- Routing whole traces (`routing.trace_scope: trace`) and tail sampling: refused at load for now.
- A recording proxy for tools with no OpenTelemetry export (Cline, Aider, Continue…): until then, put
  a gateway that logs payloads (LiteLLM, Kong) in front of them.
- OTLP metrics (`/v1/metrics`) are not received, and OTLP/gRPC is ingest only: destinations are sent
  OTLP over HTTP.
- Native-API destinations other than `posthog`, and Pub/Sub, Kinesis, SQS, Event Hubs, GCS
  (except through its S3-compatible API), Azure Blob and BigQuery.
- The APISIX JSON-log converter: send APISIX's OpenTelemetry instead
  ([LLM gateways](/docs/sources/gateways/)).

The plan of record is
[`docs/PLAN.md`](https://github.com/openspans/openspans/blob/main/docs/PLAN.md).

## Is it production ready?

It ships with unit, property, acceptance, end-to-end and per-integration tests, fuzz targets
for the decoders and a dependency audit in CI. Read [Guarantees](/docs/concepts/guarantees/) for
what stateless means for you, and [Run it in production](/docs/guides/production/).

## What is the license?

Apache-2.0. OpenSpans is made by the team behind [leader0](https://leader0.com).

## Is there a hosted version?

Yes, in early access. [OpenSpans Cloud](https://openspans.com/cloud) runs OpenSpans for you, in the
EU or the US (you choose) or in your own cloud account, and adds a durable trace archive you can
replay into a new tool. Spend by team, user and model is planned.
