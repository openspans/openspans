---
title: Delivery
description: How each destination delivers - a byte-bounded queue with an overflow policy, batching, concurrent sends, retries with Retry-After, a circuit breaker, failover, dead letters and body splitting.
---

Once a span is routed, transformed and mapped for a destination, that destination's own delivery
machinery takes over. Every destination has a separate one, which is why a slow or dead tool never
slows the others.

```
span ─▶ queue (max_bytes, overflow) ─▶ batch (max_spans, max_bytes, linger)
      ─▶ up to max_in_flight sends ─▶ retry with backoff ─▶ 2xx: delivered
                                     └─ breaker open ─▶ failover / wait
                                     └─ dropped ─▶ dead_letter (optional)
```

All of these are fields of the destination; the defaults are below.

```yaml
destinations:
  langfuse:
    preset: langfuse
    # ...
    max_in_flight: 4
    batch: { max_spans: 512, max_bytes: 1MiB, linger: 20ms }
    queue: { max_bytes: 64MiB, overflow: drop_oldest }
    retry: { max_attempts: 5, max_backoff: 30s, timeout: 10s }
    breaker: { failures: 5, cooldown: 30s }
    failover: [backup]
    dead_letter: trail
```

## Queue

A destination's queue is bounded in bytes (`queue.max_bytes`, default 64 MiB), counted as the
size of the spans' strings and values. When it is full, `queue.overflow` decides:

- **`drop_oldest`** (default): drop the oldest queued spans to make room. The newest data is kept.
- **`drop_newest`**: drop the arriving span.
- **`block`**: drop nothing. Ingest answers 429 with `Retry-After` while a queue the export is
  routed to is at least 90% full, or cannot fit the whole export. The exporter waits and retries, so
  a slow destination slows its exporters instead of losing spans. No destination receives any of a
  refused export.

Drops are counted `dropped_overflow`. Watch `router_queue_bytes{destination}` to see a queue fill.

All queues together are also bounded by `limits.memory_bytes`; see [Limits](/docs/reference/limits/).

## Batch

Spans are sent in batches of at most `batch.max_spans` (512) spans and `batch.max_bytes` (1 MiB). A
batch waits at most `batch.linger` (20 ms) for more spans before it is sent. A single span bigger
than `max_bytes` is sent alone.

## Send

Up to `max_in_flight` (4) batches are sent at once. OTLP destinations send protobuf (or JSON with
`encoding: json`), gzipped by default, with an `Idempotency-Key` per batch. Each send waits up to
`retry.timeout` (10 s) for an answer and is timed in `router_send_seconds{destination}`.

**Splitting.** A destination with `max_body` set (some presets set it to the vendor's limit:
Datadog 15 MiB, New Relic 1 MB, Raindrop 32 MiB) splits a request that is bigger in halves until
each piece fits. `router_split_requests_total` counts the extra requests.

**Passthrough.** When a request's spans all go to an OTLP destination unchanged (same encoding, no
transform, mapping or filter, and the batch and body limits allow it), the router forwards the
original bytes as one request instead of re-encoding them. See
[OTLP passthrough](/docs/reference/receivers/#otlp-passthrough-fast-path).

## Retry

What happens after a send depends on the answer:

| Answer                                                  | What happens                                       | Outcome if it ends here |
| ------------------------------------------------------- | -------------------------------------------------- | ----------------------- |
| 2xx                                                     | Done                                               | `delivered`             |
| 4xx other than 408 and 429                              | The data is at fault: dropped at once, not retried | `dropped_4xx`           |
| 408, 429, 5xx, a timeout, a connection error, no answer | Retried after a backoff                            | `dropped_retries`       |

The backoff is **full jitter**: a random wait between zero and a ceiling that starts at 100 ms and
doubles with each attempt, up to `retry.max_backoff` (30 s). A destination's own `Retry-After`
(seconds or an HTTP date) is honoured, held to `max_backoff` too. A batch is given up after
`retry.max_attempts` sends (5), or, if you set `retry.max_elapsed` (for example `5m`), once the
next wait would pass that time since its first send.

## Circuit breaker

After `breaker.failures` (5) sends in a row that failed (no answer, 408 or 5xx), the destination's
breaker opens: `router_breaker_state{destination}` is 1. While it is open, new batches wait in the
queue (under its overflow policy), or go to the `failover` destinations if there are any. After
`breaker.cooldown` (30 s) one probe send is let through (state 2, half-open); its answer closes the
breaker (0) or opens it again.

## Failover and dead letters

- **`failover: [other, ...]`**: destinations that take this one's batches while its breaker is
  open. Here they are counted `failed_over`, and the failover destination counts them again as its
  own.
- **`dead_letter: other`**: a destination that takes the batches this one drops (a 4xx, retries
  spent). A `file`, `stdout` or `webhook` destination makes sense. They are counted `dead_lettered`
  here.

Both take the spans as this destination would have sent them: with the transforms of the routes to
this destination, not of their own. What a failover must not see, drop here too.

`failover` and `dead_letter` may not form a loop; the config is refused at load if they do.

## Tuning

- **The queue fills while the destination has capacity:** raise `max_in_flight` in steps, and watch
  queue bytes, overflow, retries and the destination's 429s. A shorter `batch.linger` can help
  transformed routes at low load.
- **`ack: delivered` with a required destination:** keep its `retry.max_attempts` and
  `retry.timeout` small enough for `ingest.ack.timeout`, since the request waits for its retries.
- **The end-to-end latency** from receipt to the destination's 2xx is
  `router_ingest_to_send_seconds`; read the p95 there.

The [Performance](/docs/operations/performance/) page has stress scenarios to measure a change.
