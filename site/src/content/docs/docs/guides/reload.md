---
title: Reload a config
description: Change destinations, routes and transforms without a restart - how a reload is triggered, checked and applied, and what needs a restart.
---

OpenSpans re-reads its config file without a restart, and never swaps a good config for a bad one.

## Trigger a reload

The config is reloaded when:

- the process gets **`SIGHUP`**, or
- **the file changes**: its modification time or size, checked every 2 seconds. A Kubernetes
  ConfigMap's atomic symlink swap counts, so `kubectl apply` of a new ConfigMap reaches the
  running pods without a rollout.

```bash
kill -HUP $(pidof openspans)
```

The quick start without a file (`OPENSPANS_DESTINATIONS`) is not reloaded.

## Check before you change

Run the same validation the router will run, on the new file:

```bash
openspans check --config new.yaml          # 0: valid, 2: the reason
openspans test --config new.yaml span.json # what each destination would get
```

## What happens on reload

1. The file is read and validated, off the async runtime.
2. **If it fails** (bad YAML, an unknown key, a bad condition, a missing secret, or a change to a
   field that is read only at start), the running config stays. The reason is logged and
   `router_config_reloads_total{result="error"}` goes up. The router stays ready.
3. **If it passes**, it replaces the running config atomically, and
   `router_config_reloads_total{result="ok"}` goes up:
   - an **unchanged** destination keeps its queue, breaker, connection and metrics;
   - a **changed or removed** destination drains what it holds first (up to `shutdown.drain`);
   - a destination that names a TLS file (`tls.ca`, `tls.client_cert`, `tls.client_key`) is rebuilt
     on every reload, so a rotated certificate at the same path is read again;
   - secrets read from files (`${file:…}`, `${secret:…}`) are read again.

Alert on the error counter: a reload that silently failed leaves the old config running.

```promql
increase(router_config_reloads_total{result="error"}[10m]) > 0
```

## What applies on reload, and what needs a restart

| Applied on reload                                                             | Read at start only (a reload changing them is refused)             |
| ----------------------------------------------------------------------------- | ------------------------------------------------------------------ |
| `destinations`, `transforms`, `routing`                                       | the listeners: `server.otlp_http`, `otlp_grpc`, `admin`, `metrics` |
| `ingest.auth`, `ingest.passthrough_headers`, `ingest.json_logs`, `ingest.ack` | `limits.max_connections`                                           |
| `shutdown.*`, `limits.memory_bytes`                                           | `limits.max_request_bytes`                                         |

Sampler state (reservoir, adaptive) and daily budgets reset on every reload. `OPENSPANS_KEY` is read
again too, but from the process's environment, which a reload does not change.

If a `SIGTERM` arrives during a slow reload, the reload is abandoned and the running config is
drained at once.
