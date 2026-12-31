# Integration smoke tests

`.github/workflows/integrations.yml` runs one job per destination integration, so a failing
integration shows by name. It is `deploy/integrations/smoke.sh <name>` in each job, on
`ubuntu-latest`; run the same script locally with Docker:

```sh
cargo build --release -p openspans
deploy/integrations/smoke.sh jaeger        # or any name below; `OPENSPANS=path` picks the binary
```

It runs on a manual dispatch, nightly, and on pull requests that touch `crates/router/src/sink/**`,
the workflow or `deploy/integrations/**` (tier 1 only). Every job writes one line to its step summary:
integration, result, what was asserted.

**The check.** Each job points openspans at the integration, sends 3 traces over OTLP/HTTP and 3
over OTLP/gRPC with `telemetrygen`, and one OTLP/JSON span with `gen_ai.*` attributes (trace id and
model name known). Then two things must hold: the backend's own API (or log, where it has no API)
returns them, and `router_received_spans_total` is 13 with `router_spans_total{outcome="delivered"}`
at 13 for each destination and no other outcome above zero.

## Tier 1: self-hosted, no account (always run)

| Integration | Backend | What is asserted | Secrets |
|---|---|---|---|
| `jaeger` | Jaeger all-in-one, preset `jaeger` | query API holds 3 + 3 traces by service; the gen_ai trace has the model | none |
| `otel_collector` | OTel Collector, preset `otel_collector` | its debug exporter's log shows the 3 services and `gen_ai.request.model` (a Collector has no query API) | none |
| `tempo` | Grafana Tempo, preset `tempo` | trace by id has the model; search by `service.name` finds 3 + 3 | none |
| `phoenix` | Arize Phoenix, preset `phoenix` | REST `/v1/projects/default/spans` holds 13 spans incl. the gen_ai trace | none |
| `openobserve` | OpenObserve, `kind: otlp` with basic auth | search API: `count(*)` is 13 | none |
| `clickhouse` | ClickHouse server, the table from `destinations.md` | `SELECT`: 13 rows; `SpanAttributes['gen_ai.request.model']` is the model | none |
| `elasticsearch` | Elasticsearch 8 | `_count`: 13 documents; `_search` finds the gen_ai trace | none |
| `opensearch` | OpenSearch 2 | the same | none |
| `kafka` | Apache Kafka (KRaft) | the console consumer reads 13 records from the topic: 3 services, the gen_ai trace | none |
| `nats` | NATS server | a subscriber on `llm.>` gets 13 messages, subjects `llm.{service}.{operation}`, payload holds the trace id and model | none |
| `s3` | MinIO | SigV4 list and get: the objects hold 13 NDJSON spans incl. the gen_ai trace | none |
| `webhook` | a 30-line receiver (`receiver.py`) | 13 canonical spans, every `X-Router-Signature` HMAC verifies | none |
| `stdout_file` | none | the `file` sink holds 13 lines (mode 0600) and the `stdout` sink printed them | none |

Images are pinned by tag, or by digest where the vendor publishes no stable tag (Phoenix, and MinIO,
whose own registries no longer serve images: Chainguard's). A digest that is garbage collected, or a
tag a registry removes, makes that one job fail and name itself: re-pin it.

**Left out, on purpose.**

- *Zipkin*: there is no Zipkin preset or sink (it does not take OTLP). Nothing to test.
- *Self-hosted Langfuse, Opik and SigNoz*: each is a multi-container stack (Langfuse: web, worker,
  Postgres, ClickHouse, Redis and S3; Opik: MySQL, ClickHouse, Redis; SigNoz: ClickHouse, ZooKeeper
  and migrators) that needs minutes and gigabytes to come up, and is not reliable inside the time a
  smoke test should take. Their presets are covered in tier 2 (the cloud) and by hand.
- *Magpie, ClawMetry and cetra*: run by hand on 20 December 2026. Magpie and cetra publish an image,
  so each can have a tier 1 job; ClawMetry is a Python package that reads the agents on its machine.
- *PostHog, Slack, Discord, PagerDuty*: only vendors' clouds exist, so they stay manual
  (`docs/release.md`). Raindrop runs in tier 2 when `RAINDROP_WRITE_KEY` is set; its read-back is
  manual like the other vendors.

## Tier 2: a vendor's cloud (needs an account)

One job each, tier 2 never runs on pull requests. The keys live in one 1Password Environment, which
the job reads with `op run`: the repository holds only the secret `OP_SERVICE_ACCOUNT_TOKEN` (a
service account that can read that Environment and nothing else) and the variable
`OP_ENVIRONMENT_ID`. To turn an integration on, add its names below to the Environment. Where a key
is not in it the job **passes** and the summary says `skipped: <NAME> not set`; where the Environment
cannot be read the job fails. Otherwise it runs `openspans check --probe` (an empty
export: the key and path are accepted), sends the same 13 spans, and requires them all `delivered`
(the vendor answered 2xx). Only Langfuse has a read API simple enough to also fetch the trace back
(`GET /api/public/v2/observations`); for the others, look in the product by hand
(`docs/release.md`).

| Integration | Asserted | Required | Optional |
|---|---|---|---|
| `langfuse` | probe, delivered, trace read back | `LANGFUSE_PUBLIC_KEY`, `LANGFUSE_SECRET_KEY` | `LANGFUSE_REGION` (`eu` default, or `us`) |
| `braintrust` | probe, delivered | `BRAINTRUST_API_KEY`, `BRAINTRUST_PROJECT_ID` | |
| `langsmith` | probe, delivered | `LANGSMITH_API_KEY` | |
| `datadog` (LLM Observability) | probe, delivered | `DD_API_KEY` | `DD_SITE` (`datadoghq.com` default) |
| `honeycomb` | probe, delivered | `HONEYCOMB_API_KEY` | `HONEYCOMB_REGION` (`us` or `eu`) |
| `grafana_cloud` | probe, delivered | `GRAFANA_CLOUD_ZONE`, `GRAFANA_CLOUD_INSTANCE_ID`, `GRAFANA_CLOUD_API_KEY` | |
| `new_relic` | probe, delivered | `NEW_RELIC_LICENSE_KEY` | `NEW_RELIC_REGION` (`us` or `eu`) |
| `logfire` | probe, delivered | `LOGFIRE_WRITE_TOKEN` | `LOGFIRE_REGION` (`us` or `eu`) |
| `opik` | probe, delivered | `OPIK_API_KEY` | |
| `arize_ax` | probe, delivered | `ARIZE_SPACE_ID`, `ARIZE_API_KEY` | |
| `datadog_traces` (plain `datadog` preset) | probe, delivered | `DD_API_KEY` | `DD_SITE` |
| `weave` | probe, delivered | `WANDB_API_KEY` | |
| `mlflow` | probe, delivered | `MLFLOW_URL`, `MLFLOW_EXPERIMENT_ID` | |
| `traceloop` | probe, delivered | `TRACELOOP_API_KEY` | |
| `laminar` | probe, delivered | `LAMINAR_API_KEY` | |
| `dynatrace` | probe, delivered | `DYNATRACE_ENV_ID`, `DYNATRACE_API_KEY` | |
| `signoz` | probe, delivered | `SIGNOZ_INGESTION_KEY` | `SIGNOZ_REGION` (`us` default, or `eu`, `in`) |
| `clickstack` | probe, delivered | `CLICKSTACK_URL`, `CLICKSTACK_API_KEY` | |
| `elastic` | probe, delivered | `ELASTIC_URL`, `ELASTIC_API_KEY` | |
| `splunk` | probe, delivered | `SPLUNK_REALM`, `SPLUNK_API_KEY` | |
| `axiom` | probe, delivered | `AXIOM_API_KEY`, `AXIOM_DATASET` | `AXIOM_REGION` (`us-east-1` default, or `eu-central-1`) |
| `langwatch` | probe, delivered | `LANGWATCH_API_KEY` | |
| `raindrop` | probe, delivered | `RAINDROP_WRITE_KEY` | |
| `sentry` | probe, delivered | `SENTRY_ORG_ID`, `SENTRY_PROJECT_ID`, `SENTRY_PUBLIC_KEY` | |

Use a throwaway project in each. The script never prints a secret: the config holds `${env:NAME}`
references and the router reads them. A vendor that does not answer an empty export with 401, 403,
404 or 5xx passes the probe, even where it would refuse a real span: the *delivered* count is the
real check.
