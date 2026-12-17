---
title: Route to destinations
description: Add destinations with presets or kinds, write routes that send each span where it belongs, and preview the result before you deploy.
---

A config has two halves: **destinations** (where spans can go) and **routes** (which spans go
where). This guide builds one up.

## 1. Add destinations

A destination is either a **preset** (a vendor: you give the few fields it needs, and it fills in
the URL, path and headers) or a **kind** (a protocol with its own fields).

```yaml
destinations:
  langfuse:
    preset: langfuse
    region: eu # or us
    public_key: ${env:LANGFUSE_PUBLIC_KEY}
    secret_key: ${env:LANGFUSE_SECRET_KEY}
    map: langfuse
  phoenix:
    preset: phoenix
    url: http://phoenix.internal:6006
    allow_private: true
  braintrust:
    preset: braintrust
    api_key: ${env:BRAINTRUST_API_KEY}
    project_id: ${env:BRAINTRUST_PROJECT_ID}
  archive:
    kind: s3
    bucket: llm-traces
    region: eu-west-1
    identity: env # AWS_ACCESS_KEY_ID / AWS_SECRET_ACCESS_KEY
```

`openspans presets` prints every preset with the fields it needs and whether it has been verified
against the live service. The [OTLP presets](/docs/destinations/otlp-presets/) page has the same
table with endpoints and notes.

Things to know:

- **Secrets are references**, never literals: `${env:NAME}`, `${file:/path}`, or `${secret:name}`
  (a file in `server.secrets_dir`).
- **Private addresses and plain `http` are refused** unless `allow_private: true`: a Collector in
  your cluster needs it.
- **`map`** rewrites spans into the dialect the tool reads: `langfuse` for Langfuse,
  `openinference` for Phoenix and Arize, `genai_1_37` for Datadog LLM Observability and other
  newer readers. See [Mappings](/docs/reference/mappings/).
- **Any OTLP endpoint** works without a preset: `{kind: otlp, url: https://collector.example.com/v1/traces}`.
- Destination names are 1 to 64 of `a-z`, `0-9`, `_` and `-`.

Validate as you go, and ping each destination with an empty export:

```bash
openspans check --config config.yaml --probe
```

## 2. Write routes

```yaml
routing:
  routes:
    - name: everything-to-langfuse
      when: {}
      to: [langfuse, archive]
    - name: production-to-braintrust
      when: { environment: production, genai.operation: chat }
      sample: { rate: 0.1 }
      to: [braintrust]
    - name: expensive-calls
      when: { cost: { gt: 0.10 } }
      to: [phoenix]
  default: { to: [archive] }
```

- **`when`** is a map of conditions that must all hold; `{}` matches everything. Combine with
  `all`, `any` and `not`. Fields include `model`, `environment`, `tenant`, `status`, `duration_ms`,
  `cost`, `tags.K`, any attribute, and the normalized `genai.*` view. Operators: `in`, `glob`,
  `regex`, `exists`, `gt`/`gte`/`lt`/`lte`, `contains`. See
  [Routes and conditions](/docs/reference/routing/).
- **`routing.mode: all`** (the default) sends a span to every route it matches.
  **`mode: first`** stops at the first match.
- **`routing.default`** catches only spans no route matched. Without it they are dropped and
  counted in `router_spans_unrouted_total`.
- A route can also `sample`, have a daily `budget`, and apply `transforms`.

A bad condition (an unknown field, a regex that does not compile) stops the router at load and
names the key.

## 3. Preview

`openspans test` runs the whole pipeline on an OTLP/JSON trace export and prints, for each span,
the routes it matched, what was sampled out or filtered, and the exact span each destination would
receive, with transforms and mappings applied. Nothing is sent.

```bash
openspans test --config config.yaml span.json
cat span.json | openspans test --config config.yaml -
```

The same answer is available from a running router at `POST /v1/debug/route` on the admin port.

## 4. Watch it run

```bash
curl -s localhost:9464/metrics | grep router_spans_total
```

Each destination's `delivered` count should rise. Any other outcome tells you why a span did not
arrive; see [Troubleshooting](/docs/troubleshooting/). `GET /v1/admin/destinations` on the admin
port shows each destination's queue, breaker, last success and last error.

## Common shapes

**Fan out everything.** One route with `when: {}` and every destination in `to`.

**Errors to chat.** The `slack`, `discord` and `pagerduty` presets send one short message per span:
give them a route such as `when: { status: error }` or `when: { cost: { gt: 1 } }`.

**Only model calls.** `when: { genai.provider: { exists: true } }`, or `map: genai_only` on the
destination to keep spans that are part of an LLM call or an agent's work.

**A per-team split.** Route on `tenant` (from the ingest key) or on a tag; see
[Authenticate senders](/docs/guides/auth/).

**An A/B experiment.** Two routes with `sample: { rate: 0.5, salt: exp1 }` and
`{ rate: 0.5, salt: exp1, offset: 0.5 }` send disjoint halves of the traces to two tools.
