---
title: Quick start
description: See OpenSpans route traces in one command, put it in front of your own backend with Docker, then move to a config file.
---

This page takes you from nothing to a router you configure, in four steps. You need Docker for
steps 1 and 2; step 3 works with the binary too.

## See what your agent sends

```bash
npx openspans doctor     # or: uvx openspans doctor
```

`doctor` receives OTLP on `127.0.0.1:4318` and `:4317`. Point your agent at it, press Ctrl-C, and it
reports the calls it saw, their cost, and which fields carry prompts or personal data. It never
prints a value and sends nothing on. See the [CLI reference](/docs/reference/cli/).

## 1. See it work (Compose demo)

The demo starts OpenSpans with three destinations (Jaeger, Arize Phoenix and an OpenTelemetry
Collector) and a load generator that sends traces for 60 seconds:

```bash
mkdir openspans-demo && cd openspans-demo
curl -fsSLO https://raw.githubusercontent.com/openspans/openspans/main/deploy/compose/demo/docker-compose.yml
docker compose up
```

Then look at the same traces in each tool:

- Jaeger: <http://localhost:16686> (service `demo-agent`)
- Phoenix: <http://localhost:6006>
- The router's metrics: <http://localhost:9464/metrics>, health: <http://localhost:8888/healthz>
- The Collector: `docker compose logs collector`

Every published port binds to `127.0.0.1`. Stop it with `docker compose down`.

## 2. Put it in front of your own backend

Without a config file, OpenSpans sends everything it receives to the OTLP/HTTP endpoints named in
`OPENSPANS_DESTINATIONS` (`name=url`, comma separated). It also needs an ingest key, and refuses to
start without one, so it is never an open relay:

```bash
export OPENSPANS_KEY=$(openssl rand -hex 32)
docker run --rm -p 4318:4318 -p 4317:4317 -p 8888:8888 -p 9464:9464 \
  --add-host=host.docker.internal:host-gateway \
  -e OPENSPANS_DESTINATIONS=collector=http://host.docker.internal:4319 \
  -e OPENSPANS_KEY \
  get.openspans.com/openspans/openspans:1.2.1
```

A base URL such as `http://jaeger:4318` gets `/v1/traces` appended. The key must be at least 16
characters.

Point your exporter at the router, with the key, and watch spans arrive:

```bash
export OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318   # gRPC: :4317
export OTEL_EXPORTER_OTLP_HEADERS="authorization=Bearer%20$OPENSPANS_KEY"
curl -s localhost:9464/metrics | grep router_spans_total   # outcome="delivered" counts up
```

Write the space in the header as `%20`: `OTEL_EXPORTER_OTLP_HEADERS` is percent-decoded.

:::tip[No Docker?]
Take a static binary (Linux x86_64 or arm64) from the
[releases](https://github.com/openspans/openspans/releases), or build it with
`cargo install --git https://github.com/openspans/openspans openspans`. See
[Install and deploy](/docs/install/) for every option.
:::

## 3. Move to a config file

Past a first try, use a file. It can name several destinations, route spans between them,
redact, sample and more. The smallest useful one sends everything to one Collector:

```yaml title="config.yaml"
destinations:
  collector:
    preset: otel_collector
    url: http://localhost:4319 # not 4318: that is this router's own port
    allow_private: true # plain http / private addresses are refused unless allowed

routing:
  default:
    to: [collector]
```

Check it, then run it:

```bash
openspans check --config config.yaml           # exit 0: valid; 2: the reason
openspans check --config config.yaml --probe   # also sends each destination an empty export
openspans run --config config.yaml
```

In Docker, mount the file at `/etc/openspans/config.yaml`, the default path:

```bash
docker run --rm -p 4318:4318 -p 4317:4317 -p 8888:8888 -p 9464:9464 \
  -v "$PWD/config.yaml:/etc/openspans/config.yaml:ro" \
  get.openspans.com/openspans/openspans:1.2.1
```

:::note
With a file, ingest auth is off unless you turn it on (`ingest.auth`) or set `OPENSPANS_KEY`,
which adds its keys and turns bearer auth on. See [Authenticate senders](/docs/guides/auth/).
:::

## 4. Route to several tools

This config, from
[`examples/pii-and-alerts.yaml`](https://github.com/openspans/openspans/blob/main/examples/pii-and-alerts.yaml),
sends everything to Langfuse, sends production spans to Datadog with PII hashed, and posts errors
to Slack:

```yaml title="pii-and-alerts.yaml"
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

Before you run it, ask the router what it would do with a span. `openspans test` reads an OTLP/JSON
trace export and prints the routes each span matches and exactly what each destination would
receive, without sending anything:

```bash
openspans test --config pii-and-alerts.yaml span.json
```

For a production chat span that failed, it reports the routes `langfuse-all`, `datadog-redacted`
and `errors-to-slack`, and the Datadog copy has no `user.email` attribute. (`check` and `test` need
the referenced variables set; any values will do.)

## Next

- [How a span flows](/docs/concepts/pipeline/) explains routes, samplers, transforms and mappings.
- [Send traces from your tools](/docs/guides/send-traces/) has the exporter settings for SDKs,
  coding agents and gateways.
- [Run it in production](/docs/guides/production/) covers memory, shutdown, auth and alerts.
