---
title: Install and deploy
description: Run OpenSpans as a container, a static binary, with Docker Compose, on Kubernetes with kustomize or Helm, or on Render and Cloud Run with one click.
---

OpenSpans is one process with four ports and no storage. However you run it, the same rules apply:

| Port   | What                                                    |
| ------ | ------------------------------------------------------- |
| `4318` | OTLP/HTTP: `/v1/traces`, `/v1/logs`, `/ingest/{format}` |
| `4317` | OTLP/gRPC                                               |
| `8888` | Admin and health: `/healthz`, `/readyz`, `/v1/admin/*`  |
| `9464` | Prometheus metrics: `/metrics`                          |

The config file is read from `--config`, else `OPENSPANS_CONFIG`, else
`/etc/openspans/config.yaml`. Secrets come from `${env:NAME}`, `${file:/path}` or `${secret:name}`
(one file per secret in `server.secrets_dir`, such as a mounted Kubernetes Secret).

## Docker

The image is `get.openspans.com/openspans/openspans`, multi-arch (`linux/amd64`, `linux/arm64`), on a
distroless base, running as a non-root user. Its entrypoint is `openspans` and its command `run`.

`get.openspans.com` is a Scarf address that redirects to `ghcr.io/openspans/openspans`, where
releases are published. It tells us which companies pull the image and keeps no personal data. Pull
from `ghcr.io/openspans/openspans` directly if you'd rather not be counted.

```bash
docker run --rm -p 4318:4318 -p 4317:4317 -p 8888:8888 -p 9464:9464 \
  -v "$PWD/config.yaml:/etc/openspans/config.yaml:ro" \
  get.openspans.com/openspans/openspans:1.2.1
```

Any subcommand works the same way, for example
`docker run --rm get.openspans.com/openspans/openspans:1.2.1 presets`.

To pin the image by content rather than by tag, read the multi-arch index digest:

```bash
docker buildx imagetools inspect ghcr.io/openspans/openspans:1.2.1
```

## Binary

`npx openspans` or `uvx openspans` runs it with nothing to install, on Linux and macOS (x86_64 and
arm64):

```bash
npx openspans run --config config.yaml     # or: uvx openspans run --config config.yaml
```

Every [release](https://github.com/openspans/openspans/releases) has static (musl) binaries for
Linux x86_64 and aarch64, with `SHA256SUMS`, and macOS ones (Intel and Apple silicon, every
destination but NATS). Each tarball holds the binary, `README.md`, `LICENSE`, `CHANGELOG.md` and
`examples/`.

```bash
openspans version
openspans run --config config.yaml
```

Or build it from source (Rust; no system libraries are needed, TLS is rustls and Kafka is pure
Rust):

```bash
cargo install --git https://github.com/openspans/openspans openspans
```

`kafka` and `nats` are cargo features, on by default; build with `--no-default-features` for a
slimmer binary without them.

## Docker Compose demo

[`deploy/compose/demo`](https://github.com/openspans/openspans/tree/main/deploy/compose/demo)
runs the router with Jaeger, Arize Phoenix, an OpenTelemetry Collector and a load generator. See
[Quick start](/docs/quickstart/#1-see-it-work-compose-demo). Its ports bind to `127.0.0.1`; set
`OPENSPANS_DEMO_BIND=0.0.0.0` only after you require a key and put TLS in front, since Jaeger and
Phoenix run without auth.

## Kubernetes (kustomize)

[`deploy/k8s`](https://github.com/openspans/openspans/tree/main/deploy/k8s) holds plain
manifests: a ConfigMap with the config, a Deployment, a Service, an HPA, a PodDisruptionBudget
and a NetworkPolicy.

```bash
kubectl apply -k deploy/k8s
```

- Edit `configmap.yaml` for your destinations. It sets `server.secrets_dir: /etc/openspans-secrets`,
  where the Deployment mounts a Secret: copy `secret.example.yaml`, fill it, and reference each key
  as `${secret:key}`.
- `servicemonitor.yaml` is an optional extra for the Prometheus Operator.
- The Deployment uses `terminationGracePeriodSeconds: 40` for a 5 s `preStop` sleep, the 5 s
  `shutdown.grace` and the 20 s `shutdown.drain`. A config change to the ConfigMap is picked up by
  the running pods (see [Reload a config](/docs/guides/reload/)).

## Helm

```bash
helm install openspans oci://ghcr.io/openspans/charts/openspans
```

The main values:

| Value                                                  | Default                           | What                                                                                                    |
| ------------------------------------------------------ | --------------------------------- | ------------------------------------------------------------------------------------------------------- |
| `config`                                               | a Collector destination           | The router config, as a YAML map, rendered into a ConfigMap                                             |
| `existingConfigMap`                                    | `""`                              | Use your own ConfigMap (key `config.yaml`) instead                                                      |
| `secrets.existingSecret`                               | `""`                              | A Secret mounted at `secrets.mountPath` (`/etc/openspans-secrets`); the chart sets `server.secrets_dir` |
| `replicaCount`                                         | `2`                               | Replicas, when autoscaling is off                                                                       |
| `autoscaling.enabled`                                  | `false`                           | An HPA from `minReplicas` 2 to `maxReplicas` 10 at 70% CPU                                              |
| `pdb.enabled`                                          | `true`                            | A PodDisruptionBudget with `minAvailable: 1`                                                            |
| `serviceMonitor.enabled`                               | `false`                           | A Prometheus Operator ServiceMonitor                                                                    |
| `networkPolicy.enabled`                                | `false`                           | The NetworkPolicy ([details](/docs/reference/auth/#networkpolicy))                                      |
| `image.digest`                                         | `""`                              | Pin the image by digest ([details](/docs/reference/auth/#helm-image))                                   |
| `resources`                                            | 100m / 128Mi, limit 1 CPU / 512Mi | Pod resources                                                                                           |
| `terminationGracePeriodSeconds`, `preStopSleepSeconds` | `40`, `5`                         | Time to drain on shutdown                                                                               |

Keep the memory limit above `limits.memory_bytes` (512 MiB by default) plus headroom, or lower
`limits.memory_bytes`: see [Run it in production](/docs/guides/production/).

## Render and Cloud Run

[![Deploy to Render](https://render.com/images/deploy-to-render-button.svg)](https://render.com/deploy?repo=https://github.com/openspans/openspans)
[![Run on Google Cloud](https://deploy.cloud.run/button.svg)](https://deploy.cloud.run/?git_repo=https://github.com/openspans/openspans&dir=deploy/cloudrun)

The buttons run the [quick start without a file](/docs/reference/cli/) from the released image.
They ask where to send traces (`OPENSPANS_DESTINATIONS`) and generate the ingest key
(`OPENSPANS_KEY`). They take OTLP/HTTP only, on HTTPS port 443: point exporters at
`https://<service URL>` with `OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf`. Where to find the key,
and the memory caveat for Render's starter instance, are in
[One-click deploys](/docs/reference/one-click-deploys/).

## Hosted

Not running it yourself? [OpenSpans Cloud](https://openspans.com/cloud) runs it for you, in the EU
or the US (you choose) or in your own cloud account, with a durable trace archive you can replay
into a new tool. It is in early access, and spend by team, user and model is planned.
