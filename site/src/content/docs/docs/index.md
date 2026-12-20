---
title: What is OpenSpans?
description: OpenSpans is an open-source, stateless router for LLM and agent traces. Send every trace once; it reaches every tool you use, redacted and reshaped for each.
---

OpenSpans is a router for the traces your LLM apps and agents produce. Point your OpenTelemetry
exporter at it once, and every span goes on to every tool that should have it: Langfuse,
Braintrust, Datadog, LangSmith, Phoenix, a Kafka topic, a Slack channel, and 40+ others, at the
same time. Each destination gets its own copy, redacted, sampled and reshaped for it.

It is one binary (or a small container image) with no database and no disk. Spans pass through
memory on their way out, and every span that does not arrive somewhere is counted.

<figure class="os-figure">
  <img class="os-dark-only" src="../brand/routing.svg" alt="Agents, SDKs and gateways send traces to OpenSpans, which routes all spans to Langfuse, production spans with PII hashed to Datadog, a 10% sample to Braintrust, errors to Slack, and prompt-free copies to S3 or Kafka" />
  <img class="os-light-only" src="../brand/routing-light.svg" alt="Agents, SDKs and gateways send traces to OpenSpans, which routes all spans to Langfuse, production spans with PII hashed to Datadog, a 10% sample to Braintrust, errors to Slack, and prompt-free copies to S3 or Kafka" />
</figure>

## Why a router?

Instrumenting an agent is work you only want to do once. But the tools that read its traces
change: a team tries a new eval tool, runs two side by side, or moves off one. Security wants an
archive with no prompts in it. On-call wants errors in Slack. Finance wants to stop paying to
store every span in the most expensive tool.

With OpenSpans in the middle, each of those is a few lines of YAML, not a change to your agents:

- **Instrument once, keep your options open.** Add, remove or swap a destination in the config.
  Exporters and code stay as they are.
- **Each team gets the view it needs.** Routes decide which spans go where: all of them to one
  tool, production only to another, a sample to a third, errors to Slack.
- **Privacy per destination.** Hash emails, keys and card numbers, or drop prompts entirely,
  before a span leaves for a third party, while the internal copy stays whole.
- **Pay for what each tool needs.** Sample, filter and trim per destination.

## Why stateless?

OpenSpans keeps spans only in bounded memory queues, between the request that brought them and
the destination's answer. There is nothing to back up, migrate or scale but the process: run one
replica or ten behind a load balancer, restart them at will.

The cost is stated plainly: **a process killed with spans queued loses them**, and a destination
down for longer than its queue can hold loses the overflow. Both are counted in `/metrics`, never
silent. On `SIGTERM` the router drains its queues first. If you need replay, route a copy to a
durable destination (`kafka` or `s3`) alongside your tools. The
[guarantees page](/docs/concepts/guarantees/) goes through what this means in practice.

## What it promises

These are the rules the code is built and tested against. Each has an acceptance test that
starts the real binary and fails if the promise breaks.

| Promise                                    | In plain words                                                                                                                                                                                                                          |
| ------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Nothing touches disk**                   | No span, header or secret is written anywhere, unless you add a `file` destination (or `stdout`, which prints spans to the container log); the router warns at start for either. Its own logs never hold span content or header values. |
| **A destination is isolated**              | A slow, failing or dead destination fills only its own bounded queue. It never delays ingest or another destination.                                                                                                                    |
| **Every drop is counted**                  | Each span a route names ends in exactly one outcome of `router_spans_total`: delivered, or why not (overflow, a 4xx, retries spent, shutdown, filtered, sampled out…).                                                                  |
| **Memory is bounded**                      | Per-destination and global byte caps hold under any input. Past them, ingest answers 429 (or the overflow policy drops, counted), and `/readyz` goes false.                                                                             |
| **Ingest answers follow OTLP**             | 200, `partialSuccess`, 400 for bad data, 429/503 with `Retry-After` when the router is full, so exporters retry correctly. Size limits (as sent and as inflated) are checked before a body is decoded.                                  |
| **`ack: delivered` means delivered**       | In that mode, a 200 only follows every `required` destination's 2xx for those spans.                                                                                                                                                    |
| **Redaction is total**                     | A redacted pattern or attribute appears in no field a destination receives: span, events, links, resource, or the encoded body.                                                                                                         |
| **Secrets stay secret**                    | Secrets are referenced (`${env:…}`, `${file:…}`, `${secret:…}`), never logged, never in metric labels or admin answers.                                                                                                                 |
| **No request to a private address**        | Unless the destination allows it (`allow_private: true`). The address is checked at connect time, including NAT64, 6to4 and IPv4-compatible forms.                                                                                      |
| **A bad config never replaces a good one** | A reload that fails validation keeps the running config, logs why, and is counted.                                                                                                                                                      |

## What it is not

- **Not a backend.** There is no trace UI, search or storage: the destinations are that.
- **Not durable across restarts.** Spans live in memory; see above.
- **Not a replacement for the OpenTelemetry Collector.** The Collector is a general-purpose
  pipeline. OpenSpans is built for LLM traces: presets for 32 vendors with their auth and
  endpoints, routing on model, cost and session, PII patterns, and mappings into the conventions
  each LLM tool reads. The two work well together, in either order.

## Where to go next

- [Quick start](/docs/quickstart/): see it work in one command, then put it in front of your own
  backend.
- [How a span flows](/docs/concepts/pipeline/): the pipeline from receiver to destination.
- [Send traces from your tools](/docs/guides/send-traces/): SDKs, coding agents and gateways.
- [Destinations](/docs/destinations/): every preset and kind, and the fields they take.
