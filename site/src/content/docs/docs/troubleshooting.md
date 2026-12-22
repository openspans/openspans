---
title: Troubleshooting
description: Why spans are not arriving, and how to find out - the answers your exporter gets, the outcome counters, the admin API, and the usual causes.
---

Every span the router accepts ends in a counted outcome, so the first question is always: **what
does `/metrics` say?**

```bash
curl -s localhost:9464/metrics | grep -E '^router_(received_spans|spans|spans_unrouted|requests)_total'
```

- `router_received_spans_total` is not rising: spans are not reaching the router (or are refused at
  the door). Start with [the exporter's answers](#the-exporter-gets-an-error).
- It rises, but a destination's `router_spans_total{outcome="delivered"}` does not: look at that
  destination's other outcomes, [below](#a-destination-gets-nothing).
- `router_spans_unrouted_total` rises: spans match no route and there is no `routing.default`.

## The router does not start

It exits with code 2 and says why on stderr, naming the setting:

- **`OPENSPANS_DESTINATIONS` without `OPENSPANS_KEY`**: the quick start refuses to run open. Set a key
  of at least 16 characters.
- **An unknown key** in the config, or a value of the wrong type: fix the name it prints.
  `openspans check --config FILE` gives the same answer without starting anything.
- **A missing secret**: `${env:NAME}` with the variable unset, or `${secret:name}` without
  `server.secrets_dir` or the file.
- **A bad condition**: an unknown field, an operator that takes another value, a regex that does not
  compile.
- **`ack: delivered` with no `required: true` destination**, or two transforms hashing with
  different keys for one destination.

## The exporter gets an error

| Answer                                         | Cause                                                                                                         | Fix                                                                                  |
| ---------------------------------------------- | ------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------ |
| 401 / `UNAUTHENTICATED`                        | No key, a wrong key, or the wrong header                                                                      | `OTEL_EXPORTER_OTLP_HEADERS="authorization=Bearer%20<key>"`, with the space as `%20` |
| 403 / `PERMISSION_DENIED`                      | The key is used from outside its `allowed_cidrs`                                                              | Add the sender's address, or check behind a proxy                                    |
| 413                                            | The request is over `limits.max_request_bytes` (as sent or inflated), or bigger than a whole `block` queue    | Smaller batches at the exporter, or raise the limit                                  |
| 415                                            | A content type the router does not read                                                                       | `http/protobuf` or `http/json`                                                       |
| 400 / `INVALID_ARGUMENT`                       | Bad data: not decoded                                                                                         | Check the exporter; this is not retried                                              |
| 429 / `RESOURCE_EXHAUSTED`, with `Retry-After` | The memory cap is reached, a `block` queue is full, the key is over its rate limit, or the router is stopping | Normally transient; if it persists, a destination is down or too slow (below)        |
| 503 / `UNAVAILABLE`                            | `ack: delivered` and a required destination did not take the spans in time                                    | See that destination's outcomes                                                      |
| Connection refused / reset                     | The wrong port (4318 HTTP, 4317 gRPC), or `limits.max_connections` reached                                    |                                                                                      |
| `UNIMPLEMENTED`                                | An OTLP metrics export: `/v1/metrics` is not received                                                         | `OTEL_METRICS_EXPORTER=none`, or `OTEL_EXPORTER_OTLP_METRICS_ENDPOINT` elsewhere     |

## A destination gets nothing

Read its outcomes in `router_spans_total{destination="…"}`, and its state in
`GET /v1/admin/destinations` (on the admin port: queue bytes, breaker, last success, last error).

| Outcome rising     | Usual cause                                                                                                                                                                |
| ------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `dropped_4xx`      | The destination refuses the data or the key: a wrong API key, project id or region, or a path it does not serve. `openspans check --config FILE --probe` shows its answer. |
| `dropped_retries`  | It times out, answers 5xx, 408 or 429 every time, or cannot be reached. Look at `router_requests_total{destination,code}` and the log.                                     |
| `dropped_overflow` | It is slower than the traffic: the queue fills. Raise `max_in_flight`, check its rate limits, or raise `queue.max_bytes`.                                                  |
| `sampled_out`      | The route's `sample` drops it: as configured.                                                                                                                              |
| `filtered`         | The route's daily `budget` is spent, or the destination's `map: genai_only` dropped spans that are not LLM or agent work.                                                  |
| `failed_over`      | Its breaker is open (`router_breaker_state` 1) and a failover took the spans.                                                                                              |
| nothing at all     | No route sends spans there. Run `openspans test --config FILE span.json` with one of your spans to see which routes match.                                                 |

Common causes:

- **Private addresses.** A destination on `localhost`, a cluster address or plain `http` needs
  `allow_private: true`; without it the connection is refused.
- **The router's own port.** On one machine, a destination at `localhost:4318` sends to the router
  itself. Use another port for the backend.
- **Content is missing.** Most SDKs do not capture prompts unless told to
  (`OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT`; Claude Code has a
  [switch per kind of content](/docs/sources/coding-agents/#claude-code)), and some tools (Gemini CLI, Claude
  Code's replies) send content as log records, which reach only destinations with `logs: true`.
- **The tool shows spans but not as LLM calls.** It reads a different convention: set the
  destination's `map` (`langfuse`, `openinference`, `genai_1_37`). See
  [Mappings](/docs/reference/mappings/).
- **A preset marked unverified** may have an endpoint or header the vendor changed. The
  [OTLP presets](/docs/destinations/otlp-presets/) table says which; the `url:` and `headers:`
  fields override a preset's.

## `/readyz` is 503

The queues hold more than 90% of `limits.memory_bytes` (a destination is down or slow and its queue
is full), or a shutdown has begun. A failed reload does **not** make the router unready: watch
`router_config_reloads_total{result="error"}` and the log for that.

## A config change did not apply

The reload was refused, and the previous config is still running: the log says why, and
`router_config_reloads_total{result="error"}` went up. Changes to the listeners,
`limits.max_connections` and `limits.max_request_bytes` always need a restart. See
[Reload a config](/docs/guides/reload/).

## Still stuck?

[Open an issue](https://github.com/openspans/openspans/issues/new) with the router's version
(`openspans version`), the config with secrets as references (`GET /v1/admin/config` prints it that
way), and the `router_spans_total` lines for the destination.
