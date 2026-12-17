---
title: Run it in production
description: A checklist for running OpenSpans for real - auth and TLS, memory, replicas, graceful shutdown, health probes, the metrics to alert on, and ack modes.
---

OpenSpans has no state to look after, so running it well is mostly about four things: who can send
to it, how much memory it may use, how it stops, and what you watch.

## Checklist

- [ ] **Ingest auth is on**: `OPENSPANS_KEY` or `ingest.auth` ([Authenticate senders](/docs/guides/auth/)).
- [ ] **TLS in front** of the router for any sender outside the cluster (a load balancer or reverse
      proxy). OTLP/gRPC on 4317 is cleartext (h2c).
- [ ] **The admin port is not public**: set `server.admin_token`, and keep 8888 off the internet.
- [ ] **Secrets are references**, from a mounted Secret (`server.secrets_dir`) or the environment.
- [ ] **Memory**: the container limit sits above `limits.memory_bytes` plus headroom.
- [ ] **Shutdown**: the termination grace period covers `preStop` + `shutdown.grace` + `shutdown.drain`.
- [ ] **Probes**: readiness on `/readyz`, liveness on `/healthz`, both on port 8888.
- [ ] **Alerts** on the metrics below.
- [ ] **Every destination answers**: `openspans check --config … --probe` in your deploy pipeline.

## Memory

All queues and the requests being read share one budget, `limits.memory_bytes` (512 MiB by
default). When a destination is down, its queue fills up to `queue.max_bytes` (64 MiB each by
default), and the total can reach the budget. Past it, ingest answers 429 and `/readyz` goes 503 at
90%.

Size them together:

- Give the container more memory than `limits.memory_bytes`. The Helm chart's default limit is
  512Mi, equal to the default budget, so either raise the limit or lower `limits.memory_bytes`.
- A JSON body can cost far more than its wire size once parsed; the router estimates and charges
  that before it builds the tree. See [Limits](/docs/reference/limits/).
- With N destinations, N × `queue.max_bytes` above `limits.memory_bytes` is fine: the global cap
  still holds.

## Replicas

Run two or more replicas behind a load balancer or a Kubernetes Service. They share nothing. Know
that `reservoir`, `adaptive` and `budget` keep state per replica, so N replicas keep or spend up to
N times the configured amount; `rate` and `per_session` sampling are consistent across replicas.

The shipped manifests and chart run two replicas with a PodDisruptionBudget, and an optional HPA on
CPU.

## Graceful shutdown

On `SIGTERM`:

1. `/readyz` goes 503, but the listeners keep accepting for `shutdown.grace` (5 s), so the load
   balancer stops sending first.
2. Listeners stop taking connections; requests in flight finish (with at most half of
   `shutdown.drain`).
3. Every destination's queue is flushed, under one deadline, `shutdown.drain` (20 s).
4. What is left is counted `dropped_shutdown`. Requests that arrive after the queues close get 429.

Set Kubernetes' `terminationGracePeriodSeconds` above `preStop` + `shutdown.grace` +
`shutdown.drain`: the shipped manifests use 40 s for 5 s + 5 s + 20 s.

## Metrics to alert on

Scrape `/metrics` on port 9464. Labels are bounded: receivers, tenants, destinations, outcomes,
never a trace id or a secret.

| Watch                                                          | Why                                                       |
| -------------------------------------------------------------- | --------------------------------------------------------- |
| `router_spans_total{outcome=~"dropped_.*"}` rising             | Spans are being lost; the outcome says why                |
| `router_spans_total{outcome="dead_lettered"}` or `failed_over` | A destination is refusing data or its breaker is open     |
| `router_breaker_state == 1`                                    | A destination is down                                     |
| `router_queue_bytes` near the destination's `queue.max_bytes`  | It is falling behind                                      |
| `router_requests_total{code=~"4xx\|429\|5xx"}`                 | The destination is refusing or rate limiting              |
| `router_spans_unrouted_total` rising                           | Spans match no route and there is no default              |
| `router_config_reloads_total{result="error"}` rising           | A config change was refused; the old one is still running |
| `router_ingest_to_send_seconds` p95                            | End-to-end latency, receipt to the destination's 2xx      |

For example, the share of spans a destination failed to deliver over 10 minutes:

```promql
sum by (destination) (rate(router_spans_total{outcome=~"dropped_.*"}[10m]))
  /
sum by (destination) (rate(router_spans_total[10m]))
```

`GET /v1/admin/destinations` on the admin port shows each destination's queue, breaker, last
success and last error, without secrets. All metrics are listed in
[Health and metrics](/docs/reference/health-and-metrics/).

## Ack mode

The default, `ack: received`, answers 200 once spans are queued: fastest, but a span lost later
(restart, overflow) is not resent by the exporter. If one destination must not miss spans, mark it
`required: true` and set `ingest.ack.mode: delivered`; exporters then get 503 and retry when it
does not take them. Keep that destination's retries short enough for `ack.timeout`. See
[Ack modes](/docs/reference/ack-modes/).

## Kubernetes NetworkPolicy

The shipped NetworkPolicy opens ingest (4317, 4318) to everyone, limits egress to DNS and port 443,
and keeps metrics and admin to the release's namespace. Add Prometheus in another namespace with
`networkPolicy.metricsFrom`, and in-cluster destinations with `networkPolicy.allowInCluster` or
`extraEgress`. See [NetworkPolicy](/docs/reference/auth/#networkpolicy).

## Logs

The router logs JSON lines to standard output, at `info` unless `RUST_LOG` says otherwise. Its logs never
hold span content or header values. A `stdout` or `file` destination does write span content, and
the router warns at start when one is configured.
