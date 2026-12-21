---
title: Guarantees
description: What a stateless router can and cannot promise - where spans live, what is lost on a restart, how every drop is counted, and how ack modes move the risk.
---

OpenSpans is **stateless on purpose**. This page says exactly what that buys you, what it costs,
and the promises that hold either way.

## Where a span lives

A span exists in the router only between the request that brought it and the destination's 2xx.
In between it sits in that destination's queue, in memory, bounded in bytes. There is no database,
no disk queue and no replay.

That means:

- **A restart loses what is queued.** On `SIGTERM` (or Ctrl-C) the router first stops taking new
  work and drains every queue, for up to `shutdown.drain` (20 s by default). Whatever is still
  queued after that is counted as `dropped_shutdown`. A crash or `SIGKILL` loses the queues
  without counting them.
- **A long outage loses the overflow.** A destination that is down longer than its queue can
  hold (`queue.max_bytes`, 64 MiB by default) drops spans by its overflow policy, counted as
  `dropped_overflow`, or pushes back on your exporters with `overflow: block`.
- **Need replay?** Route a copy to a durable destination (`kafka` or `s3`) alongside your tools.

In exchange, there is nothing to back up, migrate or rebalance: scale by running more replicas
behind a load balancer.

## Every drop is counted

Each span a route names, for each destination, ends in exactly one outcome of
`router_spans_total{destination,outcome}`:

| Outcome            | Meaning                                                                                                |
| ------------------ | ------------------------------------------------------------------------------------------------------ |
| `delivered`        | The destination answered 2xx                                                                           |
| `rejected`         | The destination answered 2xx with an OTLP partial-success rejection count for these spans              |
| `sampled_out`      | The route's sampler dropped it                                                                         |
| `filtered`         | The route's daily budget was spent, or the destination's `map` (such as `genai_only`) dropped it       |
| `dropped_overflow` | The destination's queue was full                                                                       |
| `dropped_4xx`      | The destination refused the data (a 4xx other than 408 and 429): not retried                           |
| `dropped_retries`  | Every retry failed (`retry.max_attempts` or `retry.max_elapsed` reached)                               |
| `dropped_shutdown` | Still queued when the shutdown drain ran out                                                           |
| `dead_lettered`    | Dropped here, and taken by this destination's `dead_letter` (which counts it again as its own)         |
| `failed_over`      | Taken by a `failover` destination while this one's breaker was open (which counts it again as its own) |

Spans that match no route and have no `routing.default` are counted in
`router_spans_unrouted_total`. Log records have the same outcomes in `router_logs_total`. Nothing
disappears silently: if `delivered` is lower than what you sent, the other outcomes say why.

## A destination is isolated

Each destination has its own queue, batcher, senders and circuit breaker. A slow, failing or dead
destination fills only its own bounded queue; ingest and every other destination carry on at full
speed. The only links between destinations are the ones you configure: `failover` and
`dead_letter`.

## Memory is bounded

Two caps hold under any input: each destination's `queue.max_bytes`, and the router-wide
`limits.memory_bytes` (512 MiB by default) across all queues and requests being read. Past them,
ingest answers **429** (gRPC `RESOURCE_EXHAUSTED`) with `Retry-After`, so exporters back off and
retry, and `/readyz` goes 503 once the queues hold more than 90% of the cap. See
[Limits](/docs/reference/limits/).

## When does the exporter get its 200?

That is the [ack mode](/docs/reference/ack-modes/), and it decides where the risk sits:

| `ingest.ack.mode`    | 200 when                                                                       | Trade-off                                                                                                                                      |
| -------------------- | ------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------- |
| `received` (default) | The spans are decoded and queued                                               | Lowest latency. A span lost after the 200 (restart, overflow) is counted, but the exporter will not resend it.                                 |
| `delivered`          | Every destination marked `required: true` answered 2xx for the request's spans | The exporter waits. If a required destination drops a span, or `ack.timeout` passes, it gets 503 with `Retry-After` and sends the batch again. |

With `delivered`, an exporter retry can deliver a span twice to a destination that already had it;
most backends upsert by span id.

## Privacy and security promises

- **Redaction is total.** A redacted pattern or attribute appears in no field a destination
  receives: the span, its events and links, the resource, or the encoded body. Redaction is also
  idempotent. The built-in PII patterns are heuristics, though: they find what looks like an email
  or a card number, and miss what is written another way. To keep content out of a destination,
  drop it (`redact.content: drop`, a denylist of the known content fields), and where it must never
  leave, list what may with `include_only`. See [Redact PII](/docs/guides/redact-pii/).
- **Secrets stay secret.** The config only references secrets (`${env:NAME}`, `${file:/path}`,
  `${secret:name}`). They are never logged, never in metric labels, and shown as references or
  `<redacted>` by the admin API.
- **No request to a private address** unless the destination sets `allow_private: true`. Plain
  `http` is refused too. The address is checked when the connection is made, so DNS cannot be used
  to sneak around it, including NAT64, 6to4 and IPv4-compatible IPv6 forms. (`kafka` and `nats` check their brokers when the config loads instead: see
  [Kafka and NATS](/docs/destinations/kafka-and-nats/).)
- **Nothing touches disk**, except a `file` destination you configure.
- **A bad config never replaces a good one.** A reload that fails validation keeps the running
  config, logs why and counts `router_config_reloads_total{result="error"}`.

## How these are kept

Every promise above has an acceptance scenario that starts the real `openspans` binary, sends real
OTLP to it, runs fake destinations on real ports, and injects the fault that would break the
promise: a destination down, slow, or answering 429, 400 or 503; a reload with a bad config;
`SIGTERM` mid-send; the memory cap reached. Thirteen destinations also run for real in CI every
night ([Integration tests](/docs/operations/integration-tests/)).
