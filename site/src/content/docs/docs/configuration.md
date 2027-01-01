---
title: Configuration file
description: Every key of the OpenSpans config file, with its default and a link to where it is explained - server, limits, ingest, shutdown, destinations, transforms and routing.
---

The config is one YAML (or JSON) file, read from `--config`, else `OPENSPANS_CONFIG`, else
`/etc/openspans/config.yaml`. It has seven top-level keys, all optional. **An unknown key anywhere is
refused at load**, naming it, so a typo never passes silently. `openspans check` runs the same
validation.

Values:

- **Sizes** are a number of bytes or a unit: `512MiB`, `1MiB`, `16MiB`, `15MiB`.
- **Durations** take a unit: `20ms`, `5s`, `5m`, `1h`.
- **Secrets** are references, written as a string: `${env:NAME}` (an environment variable),
  `${file:/path}` (a file's contents) or `${secret:name}` (the file `name` in `server.secrets_dir`).
  They can appear in any string value, including map keys such as ingest keys. One that does not
  exist is refused; one that is empty gets a warning that names it, from `check` and in the log.

The defaults below are the code's.

## `server`

```yaml
server:
  otlp_http: 0.0.0.0:4318 # POST /v1/traces, /v1/logs, /ingest/{format}
  otlp_grpc: 0.0.0.0:4317 # TraceService/Export, LogsService/Export
  admin: 0.0.0.0:8888     # /healthz, /readyz, /v1/admin/*, /v1/debug/route
  metrics: 0.0.0.0:9464   # /metrics
  admin_token: ${secret:admin_token} # unset: /v1/admin/* and /v1/debug/* answer on loopback only
  secrets_dir: /etc/openspans-secrets # unset: ${secret:...} is refused
```

The listeners are read at start; a reload that changes them is refused. See
[Ports and receivers](/docs/reference/receivers/) and [Admin API](/docs/reference/admin-api/).

## `limits`

```yaml
limits:
  memory_bytes: 512MiB      # queues and requests being read, together; past it ingest answers 429
  max_request_bytes: 16MiB  # one request, as sent and as inflated; past it 413
  max_connections: 4096     # open ingest connections (HTTP and gRPC)
```

`memory_bytes` applies on reload; the other two are read at start. See
[Limits](/docs/reference/limits/).

## `ingest`

```yaml
ingest:
  ack:
    mode: received          # or delivered: 200 only once every `required` destination has the spans
    timeout: 5s
  auth:
    mode: none              # none | bearer | header
    header: x-router-key    # the header read under mode: header
    keys:
      ${secret:acme_key}:
        tenant: acme                              # required
        environment: prod                         # becomes deployment.environment, wins over the payload's
        rate_limit: {per_second: 100}             # past it: 429, Retry-After: 1
        allowed_cidrs: [10.0.0.0/8, 2001:db8::/32]  # else 403
  passthrough_headers: [authorization]  # request headers sent on to every destination
  json_logs:
    generic:
      fields: {id: request_id, request_model: llm.model}  # POST /ingest/generic: target -> dotted path
```

- `OPENSPANS_KEY` in the environment adds keys as tenant `default` and turns `none` into `bearer`.
- `delivered` needs at least one destination with `required: true`, and a `timeout` above 0.
- `passthrough_headers` may not hold the header auth reads its key from, nor framing headers such as
  `content-type`, `content-encoding` or `host`.

See [Ack modes](/docs/reference/ack-modes/), [Auth and tenancy](/docs/reference/auth/) and, for the
`generic` field targets, [Ports and receivers](/docs/reference/receivers/#receivers).

## `shutdown`

```yaml
shutdown:
  grace: 5s   # after SIGTERM: /readyz is 503 but listeners still accept (0 allowed)
  drain: 20s  # then: one deadline to flush every queue; what is left is dropped_shutdown
```

See [Reload and shutdown](/docs/reference/reload-and-shutdown/#shutdown).

## `destinations`

A map from a name (1 to 64 of `a-z`, `0-9`, `_`, `-`) to a destination. Each is a `preset` (a vendor)
or a `kind` (a protocol); without either it is `kind: otlp`.

```yaml
destinations:
  name:
    preset: langfuse        # a vendor: fills url and headers from its own fields (region, api_key, ...)
    kind: otlp              # otlp | webhook | stdout | file | kafka | nats | clickhouse
                            #   | elasticsearch | opensearch | posthog | s3 (default: the preset's, else otlp)
    url: https://collector.example.com/v1/traces  # a preset's url replaces its host
    headers: {x-extra: "${env:X}"}  # win over a preset's
    allow_private: false    # private addresses and plain http are refused unless true
    gzip: true              # default: true for otlp, false for the others
    encoding: protobuf      # otlp: protobuf | json
    required: false         # ingest.ack.mode: delivered waits for this one
    logs: false             # also OTLP log records
    logs_url: https://other.example.com/v1/logs  # default: the url with /v1/traces -> /v1/logs
    max_body: 15MiB         # unset: no splitting (a preset may set it)
    max_in_flight: 4
    map: none               # none | genai_1_37 | genai_legacy | openinference | langfuse | genai_only
    batch: {max_spans: 512, max_bytes: 1MiB, linger: 20ms}
    queue: {max_bytes: 64MiB, overflow: drop_oldest}   # drop_oldest | drop_newest | block
    retry: {max_attempts: 5, max_backoff: 30s, timeout: 10s}   # max_elapsed: unset
    breaker: {failures: 5, cooldown: 30s}
    failover: [other]       # take this one's batches while its breaker is open
    dead_letter: other      # takes the batches this one drops
    tls: {ca: /etc/tls/ca.pem, client_cert: /etc/tls/c.pem, client_key: /etc/tls/k.pem}
    method: POST            # webhook: POST | PUT
    format: otlp_json       # webhook: otlp_json | canonical | untrace; stdout: pretty | ndjson;
                            #   kafka: otlp_proto | otlp_json
```

The fields each kind adds:

| Kind                          | Fields                                                                                                                                                                                                                 | Page                                                                                                     |
| ----------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------- |
| `otlp`, `stdout`              | none                                                                                                                                                                                                                   | [OTLP presets](/docs/destinations/otlp-presets/), [stdout and file](/docs/destinations/stdout-and-file/) |
| `webhook`                     | `signing_secret`                                                                                                                                                                                                       | [Webhooks](/docs/destinations/webhooks/)                                                                 |
| `file`                        | `path`                                                                                                                                                                                                                 | [stdout and file](/docs/destinations/stdout-and-file/)                                                   |
| `kafka`                       | `brokers`, `topic`, `per` (`span` or `batch`), `max_message_bytes`                                                                                                                                                     | [Kafka and NATS](/docs/destinations/kafka-and-nats/)                                                     |
| `nats`                        | `servers`, `subject`, `token`                                                                                                                                                                                          | [Kafka and NATS](/docs/destinations/kafka-and-nats/)                                                     |
| `clickhouse`                  | `table`, `database`, `user`, `password`                                                                                                                                                                                | [Databases](/docs/destinations/databases/)                                                               |
| `elasticsearch`, `opensearch` | `index`, `user`, `password`, `api_key`                                                                                                                                                                                 | [Databases](/docs/destinations/databases/)                                                               |
| `posthog`                     | `api_key`, `host`                                                                                                                                                                                                      | [Databases](/docs/destinations/databases/)                                                               |
| `s3`                          | `bucket`, `region`, `endpoint`, `prefix`, `key`, `access_key`, `secret_key`, `session_token`, `path_style`, `identity`, `role_arn`, `token_file`, `sts_endpoint`, `metadata_url`, `object_max_bytes`, `object_max_age` | [S3](/docs/destinations/s3/)                                                                             |

Presets take their own fields (`openspans presets` lists them). How the delivery fields behave is
in [Delivery](/docs/concepts/delivery/); every common field is also in the
[destinations overview](/docs/destinations/).

## `transforms`

A map from a name to a transform. Routes name the transforms to apply to their destinations' copies.

```yaml
transforms:
  name:
    redact:
      content: drop                     # or keep (the default): only known metadata and numbers stay
      keep: [team, app.*]               # with content: drop, your own attributes that stay too
      attributes: [user.email, secret.*] # names or globs, removed everywhere
      patterns: [email, phone, credit_card, ssn, iban, ip, api_key, jwt, private_key, secret, url_password, home_path, {name: order, pattern: "ORD-\\d+"}]
      allow: ["@example\\.com$"]        # a match one of these matches is kept
      with: mask                        # mask (the default) | hash | remove
      key: ${secret:pii_key}            # for with: hash
    include_only: [gen_ai.*]            # keep only these attributes
    delete: [debug.*]
    rename: {old.name: new.name}
    set: {team: search}                 # a string, number or boolean each
    truncate: {max_bytes: 4096}
    user_identity: drop                 # or keep (the default): user.* and enduser.*
    encrypt: {fields: [gen_ai.input.messages], key: "${secret:enc_key}"}  # AES-256-GCM, a 32-byte base64 key
    enrich: {cost: true, tenant: acme, route: true}
```

See [Transforms and redaction](/docs/reference/transforms/) and the guide
[Redact PII and drop prompts](/docs/guides/redact-pii/).

## `routing`

```yaml
routing:
  mode: all                 # all: every matching route; first: the first match only
  trace_scope: span         # the only value for now (trace is planned and refused)
  default:                  # spans no route matched; unset: dropped, counted unrouted
    to: [archive]
    transforms: []
  prices:                   # USD per 1M tokens, by model-name prefix, over the built-in table
    my-finetune: {input: 3.0, output: 6.0}   # optional: cache_read, cache_write
  routes:
    - name: prod-gpt        # required
      when: {model: "gpt-*", environment: production}  # unset or {}: every span
      sample:
        mode: rate          # rate | per_session | reservoir | adaptive
        rate: 1.0           # 0 to 1 (rate, per_session)
        salt: ""            # independent hashes per salt
        offset: 0.0         # where the kept range starts (A/B splits)
        traces: 1000        # reservoir: traces per window
        target_spans_per_sec: 50  # adaptive
        window: 1h          # reservoir 1h, adaptive 10s by default
      budget: {cost_usd_per_day: 50}
      transforms: [safe]
      to: [langfuse]        # required
```

See [Routes and conditions](/docs/reference/routing/) for `when`, and
[Sampling and budgets](/docs/reference/sampling/).

## Environment variables

| Variable                 | What                                                                                                                |
| ------------------------ | ------------------------------------------------------------------------------------------------------------------- |
| `OPENSPANS_CONFIG`       | The config file, when `--config` is not given                                                                       |
| `OPENSPANS_KEY`          | Ingest keys (comma separated, 16+ characters each), added as tenant `default`; turns auth on                        |
| `OPENSPANS_DESTINATIONS` | Without a config file: `name=url,...` OTLP/HTTP endpoints that receive everything ([CLI](/docs/reference/cli/))     |
| `RUST_LOG`               | The log filter (default `info`)                                                                                     |
| any                      | Read by `${env:NAME}` references, and by the `s3` destination's `env`, `web_identity` and `gke_metadata` identities |

## Examples

The repository's [`examples/`](https://github.com/openspans/openspans/tree/main/examples) are
checked in CI:

- [`minimal.yaml`](https://github.com/openspans/openspans/blob/main/examples/minimal.yaml): everything to one Collector;
- [`pii-and-alerts.yaml`](https://github.com/openspans/openspans/blob/main/examples/pii-and-alerts.yaml): Langfuse, Datadog with PII hashed, errors to Slack;
- [`multi-destination.yaml`](https://github.com/openspans/openspans/blob/main/examples/multi-destination.yaml) and [`config.yaml`](https://github.com/openspans/openspans/blob/main/examples/config.yaml): several tools at once;
- [`multi-tenant.yaml`](https://github.com/openspans/openspans/blob/main/examples/multi-tenant.yaml): a key, rate limit and destination per team.
