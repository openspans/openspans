# Changelog

All notable changes are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/);
versions follow [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Fixed

- A key left empty (`LANGFUSE_SECRET_KEY=` in an env file, a CI secret nobody created) went
  unnoticed: `openspans check` said ok, and the destination then refused every span. `check` and
  `run` now warn and name it: `${env:LANGFUSE_SECRET_KEY}: its value is empty`. An unset variable is
  refused, as before.

## [1.3.0] - 2026-12-31

### Added

- Send traces to [Magpie](https://github.com/magpiedb/magpie) with `preset: magpie`: give its
  `url`, and an `api_key` only if it runs with `--auth keys`.
- Send traces to [ClawMetry](https://github.com/vivekchand/clawmetry) with `preset: clawmetry`:
  give its dashboard `url`, and an `api_key` from another host. It is sent OTLP/JSON, which a plain
  install takes.
- Send traces to [cetra](https://github.com/cetra-ai/cetra) with `preset: cetra`: give a key and a
  `region` (`eu` or `us`), or the `url` of a self-hosted one. Its cloud is not yet checked against
  an account.

## [1.2.1] - 2026-12-23

### Fixed

- `ip` took paths in code for IPv6 addresses (`StatusCode::FORBIDDEN` became
  `StatusCo[REDACTED]ORBIDDEN`), and `phone` took a diff's line numbers (`@@ -656,7 +656,18 @@`) and
  sizes (`+1000k`) for phone numbers. An address now stands on its own, and a phone number has 7
  digits or more.
- `ip` left most of an IPv4 address written as IPv6, as Node's servers log one:
  `::ffff:203.0.113.9` became `[REDACTED].0.113.9`. It now goes whole.
- `openspans doctor … | head` ended in a panic (`failed printing to stdout: Broken pipe`), and so did
  `presets`, `test`, `check` and `version`: a reader that leaves early now ends them quietly, with
  the exit code they would have had. `run` is unchanged.

## [1.2.0] - 2026-12-23

### Added

- `npx openspans` and `uvx openspans` run it with nothing to install, on Linux and macOS.
- Redaction patterns for what coding agents leak: `private_key` (PEM blocks, cut short or whole),
  `secret` (a value after a name such as `DB_PASSWORD=`, a flag, a header or `-u user:`, and the
  whole value of an attribute named like one, such as `db.password`), `url_password` and
  `home_path`. The last three hide the value and keep the text around it. **Upgrade note:** these
  four names used to be read as regexes matching those words; write `{name: x, pattern: secret}`
  for that.
- A secret that `secret` or `url_password` finds in one place is hidden everywhere else in the same
  span or log record, with the same hash: an agent that reads `DB_PASSWORD=…` and then repeats it in a
  sentence no longer gives it away. Only for values of 8 characters or more with a letter and a digit.
- `secret` also reads a name before its value (`{"name": "DB_PASSWORD", "value": "…"}`, YAML, XML),
  `.netrc`, npm's and Docker's `auth`, `mysql -p…`, `sshpass -p …`, signed links (`X-Amz-Signature`,
  `sig=`) and more names (`Pwd`, `AccountKey`, `ENCRYPTION_KEY`, …).
- `api_key` also finds xAI, Perplexity, Replicate, Tavily, LangSmith, Databricks, Supabase, Shopify,
  DigitalOcean, Docker, Linear, Notion, Atlassian, Vault, Doppler, Grafana, New Relic, Sentry, Fly.io,
  age, Telegram and Discord keys; `jwt` finds a token a tool cut short.

### Fixed

- `map:` keeps a tool call's id as it came. In a message event, one that reads as a number was
  rewritten (`0e0` became `0.0`), so the result no longer matched its call.
- The `api_key` pattern also finds GitHub fine-grained, GitLab, Slack app and webhook, Google OAuth,
  Hugging Face, Groq, npm, PyPI, Stripe, SendGrid and temporary AWS keys. A destination that already
  uses it has more hidden after the upgrade.
- Of a transform's patterns, those that know a value by its shape (`private_key`, `api_key`, `jwt`)
  run first, then those that know it by the text around it, then the rest, whatever order they are
  written in: `email` can no longer take the middle out of a password and leave its end.
- `home_path` leaves accounts that are nobody's name (`/home/runner`, `/home/ubuntu`,
  `/Users/Shared`, …).
- Every built-in pattern missed a match right after a line break written as `\n` (tool output kept as
  JSON in a string) or a terminal's colour: a key, a card number or an SSN at the start of a line
  passed whole. `email` took the `n` for a letter of the address and left a `\` behind, so the text
  was no longer JSON.
- `credit_card` missed a card with other digits beside it (`4111111111111111 12/27`), and took the
  digits after a decimal point for one (`0.4111111111111111`: one in ten long decimals).
- A number hidden in JSON text left no JSON (`{"card":[REDACTED]}`): it is now a string.
- `credit_card` no longer takes a time in milliseconds, microseconds or nanoseconds for a card.
- A private key that a diff removes (`-` before each line) is hidden, and so is the secret after an
  `Authorization` scheme of a vendor's own (`DeepL-Auth-Key …`).
- `secret` leaves a variable named like a secret (`api_key=api_key`, `req.body.password`), and `home_path`
  no longer breaks JSON after a bare `C:\Users\`.
- A redaction label whose hash is all digits could pass for a card number and be hashed again by
  `credit_card`, which broke joins on it.
- The docs site's install commands named image 1.0.0, which has neither of the redaction fixes
  since. They now follow each release.

## [1.1.0] - 2026-12-22

### Security

- `redact.patterns` could leave a match behind when hiding one exposed another: with `credit_card`
  and `ip`, `444444444444444444444::b` came out as a 17-digit number that passes for a card, next to
  the hidden address. The built-in patterns now run again until none finds more; text still not
  settled after 8 passes is masked whole.

### Added

- `openspans doctor`: point your agent at it (or give it an OTLP/JSON file) and it reports the
  model and tool calls, tokens and cost, and which fields carry prompts or personal data, without
  ever printing a value.
- macOS binaries (Intel and Apple silicon) in every release, with every destination but NATS.

### Changed

- **`redact.content: drop` keeps only what is known not to be content**, instead of removing the
  content fields we know of, so what a new SDK version adds cannot get through. Known metadata stays
  (model, tokens, cost, ids, agent and tool names, error type), with the numbers and booleans that
  are not under a content field's name, and everything else goes. Of a span's name the first word
  stays, and the rest where it is metadata too (`chat gpt-4o`): some SDKs write a task or a log
  message there. **Upgrade note:** your own string attributes, tags and metadata maps are now dropped
  too; list the ones a destination needs in the new `redact.keep: [team, app.*]`, with `name` for
  span names as they are. See
  [what `content: drop` keeps](docs/routing.md#what-content-drop-keeps).
- Claude Code and the Claude Agent SDK: the documented setup sends traces (a span per model request
  and tool call), so their calls route, transform and cost like any other agent's. It used to send
  metrics, which the router refuses.
- An OTLP metrics export is still refused, and the answer now says which setting stops it.
- Price table refreshed (2026-12). Models the vendors no longer price (Claude 3.x, Gemini 1.5,
  `deepseek-chat`, `deepseek-reasoner`, `mistral-medium`, `codestral`, `open-mistral-nemo`) have no
  built-in price: add them to `routing.prices` if you still need one.
- `routing.prices` entries take optional `cache_read` and `cache_write`.

### Fixed

- `map:` keeps tool calls. A mapping used to delete the tool calls and tool results of a trace that
  was not already in the destination's dialect; now it writes their ids, names, arguments and
  results in that dialect. A tool span's arguments and result become its input and output in
  `openinference` and `langfuse`, and a message's other parts go along as JSON.
- `map:` removes only what it wrote again. An input that holds more than its messages (an agent's
  state, a whole request) stays, and so does a second list that says something the first does not.
- `genai.has_content` is true for an input or output that is data (a structured answer), and false
  for a span whose SDK sent its messages without their content.
- Cost: cached input tokens are priced at cache rates instead of as fresh input, and a model the
  price table does not list has no cost instead of an older model's (`gpt-5.9` was billed as
  `gpt-5`) or, unless `routing.prices` has it, the requested model's. Built-in names now match
  exactly or with a version or date suffix, Llama names with any suffix; `routing.prices` keys are
  still prefixes.
- More cached tokens than input tokens (older Strands versions, for Anthropic) means the input count
  leaves them out: they are added to it.
- Claude Code's `cost_usd` is read as the call's stated cost.
- Langfuse `usage_details` cache buckets are now counted in the input tokens.
- `map` writes the cached tokens under each dialect's own names. For Langfuse they are left out of
  `input`, as it defines it.

## [1.0.2] - 2026-12-22

### Security

- A `failover` or `dead_letter` destination no longer gets what its own routes hide from it. It got
  the spans as the failing destination would have, so a destination that drops content was sent
  prompts whenever it stood in for one that does not. This holds where the failing destination has a
  `rename` or a `map` too, which then queues both forms of a span.

## [1.0.1] - 2026-12-21

### Security

- `redact.content: drop` let content through in several conventions; it now removes:
  - log records' content attributes, as an event's: a Claude Code conversation with
    `OTEL_LOG_RAW_API_BODIES` (its `body` attribute) passed through whole, and so did Claude Code's
    and Gemini CLI's `prompt`, `response`, `tool_parameters`, `function_args`, `request_text`,
    `response_text` and `error`;
  - tool arguments, results and definitions: `ai.toolCall.args` / `result` and `ai.value(s)`
    (Vercel AI SDK), `tool_arguments`, `tool_response`, `final_result` and
    `pydantic_ai.all_messages` (Pydantic AI), `tool.parameters`, `tool.description`, `llm.tools`,
    `llm.function_call` and prompt templates (OpenInference), `llm.request.functions`, MCP, Chroma,
    CrewAI and prompt template variables (OpenLLMetry), `request_data` / `response_data`
    (Logfire), `tool.result` (Strands), Claude Code's span attributes, and GenAI retrieval and
    evaluation text;
  - **behaviour change:** error text, because it quotes what failed: `exception.message`,
    `exception.stacktrace`, `error.message`, `langfuse.observation.status_message`, and the span's
    status message (blanked). The status code, `exception.type` and `error.type` stay, and Slack,
    Discord and PagerDuty alerts name the error type when the message is gone. Transforms merge
    per destination, so an error tracker that needs the message must be a destination of its own.

  `docs/routing.md` names every key it removes. It is still a denylist: where content must never
  leave, use `include_only` (`SECURITY.md` no longer says otherwise).

### Changed

- Install commands, the one-click deploys, the Compose demo, the Kubernetes manifest and the Helm
  chart pull `get.openspans.com/openspans/openspans`, a Scarf address that redirects to `ghcr.io/openspans/openspans` (still where
  releases are published), so we can see which companies use OpenSpans. Pulling from GHCR
  directly works as before.
- Compose demo: runs the published image instead of building from source, with its configs
  inline, so `docker-compose.yml` runs on its own without cloning the repository.

## [1.0.0] - 2026-12-17

### Security

- Helm chart and `deploy/k8s` NetworkPolicy: `networkPolicy.metricsFrom` peers now reach the
  metrics port (9464) only, no longer the admin port (8888). Remote administration is a separate
  opt-in list, `networkPolicy.adminFrom` (default empty). **Upgrade note:** a scraper that read
  `/healthz` or `/v1/admin/*` through `metricsFrom` must be added to `adminFrom`.
- Compose demo: every published port binds to `127.0.0.1` by default; set `OPENSPANS_DEMO_BIND`
  to expose it deliberately (see `deploy/compose/demo/README.md`).

### Added

- OTLP passthrough fast path: a destination whose pipeline is the identity (same OTLP encoding,
  no transform, mapping, filter or body split, and every span of the request goes there) receives
  the request's original bytes as one request, preserving resource/scope grouping and keeping
  requests separate without re-encoding.
- Sources: Pi and Pi Durable (docs/sources.md), and a `pi` convention in the normalized view:
  `pi.coding.*` spans give operation, provider, model, tool and errors to routing and to the
  mappings.
- `s3` workload identity: `identity: web_identity` (or auto with `AWS_WEB_IDENTITY_TOKEN_FILE`)
  exchanges the IRSA token at STS `AssumeRoleWithWebIdentity`; `identity: gke_metadata` (or auto
  with `GCE_METADATA_HOST`/`GCE_METADATA_IP`/`GOOGLE_CLOUD_PROJECT`/`metadata_url`) uses the GKE
  metadata server bearer token. Tokens are cached and refreshed before they expire.
- `s3` object coalescing: `object_max_bytes` (default 8 MiB) and `object_max_age` (default 500 ms)
  roll concurrent batches into one bounded in-memory object; the PUT answers every waiting batch,
  pending admission is checked under the limit, a canceled waiter is removed before a flush starts,
  and roll-up ids are deterministic from member batch keys.
- `s3` accepts a `session_token` and falls back to AWS standard environment credentials
  (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`).
- **Destinations**: the `raindrop` preset (OTLP/HTTP traces to Raindrop; a Bearer write key, an
  optional `project`). A preset may set a destination's default `map`; `raindrop` maps to
  `genai_1_37`.
- A smoke test per integration (`.github/workflows/integrations.yml`, nightly and on sink changes):
  13 self-hosted backends in containers, each checked through its own query API, and SaaS presets
  when their secrets are set ([docs/integrations.md](docs/integrations.md)).
- `OPENSPANS_KEY`: one ingest key or a comma-separated list from the environment. Its keys join
  `ingest.auth.keys` (tenant `default`) and turn on bearer auth where the config has none, so
  setting it never leaves ingest open.
- One-click deploys: a Render Blueprint (`render.yaml`) and a Cloud Run button
  (`deploy/cloudrun/app.json`). Each generates `OPENSPANS_KEY` and pins the released image;
  `scripts/release.sh set-version` moves the pin.

### Changed

- The README's quick start and `deploy/k8s` pin the released image (`ghcr.io/openspans/openspans:X.Y.Z`)
  instead of `:latest`; `scripts/release.sh set-version` moves them with the one-click deploys.
- Helm chart: `image.digest` pins the image by digest (`repository@digest`, `image.tag` ignored).
- Release workflow: pull-request and manual dry runs build the image and package the chart with
  read-only permissions (`image-check`, `chart-check`); only a release runs the jobs with
  `packages: write`. Checkouts that never push no longer keep the token in `.git`.
- The Dockerfile's base images are pinned by digest, refreshed weekly by Dependabot.
- A weekly `advisories` workflow runs `cargo deny check advisories` on main, so a new advisory
  shows up between pull requests.
- Reduce copies when forwarding original OTLP requests. Skip phone, card and IBAN regexes
  on digit-free fields. See [measurements and stress checks](docs/performance.md).
- The resource `schemaUrl` is no longer copied into the scope's schema URL; resource and scope
  schema URLs stay separate, and OTLP output now writes the resource-level `schema_url`.
- Kafka `per: span` groups spans by partition (the unit of a produce call) instead of one call per
  run of equal trace prefixes, so interleaved traces cost one call per partition, not per span.
  A retry resends only the failed partition chunk.
- Span and log byte accounting now counts the scope and schema fields.
- The canonical JSON (`webhook`, `file`, `stdout`, `s3`, `elasticsearch`) carries `scope.schema_url`,
  `resource_schema_url` and the dropped attribute, event and link counts when set; PII hiding and
  `truncate` no longer touch schema URLs.
- Convention fixtures (`crates/router/tests/fixtures/conventions/`) are real SDK exports captured
  2026-12-17 (see the fixture README for SDK versions and capture notes, including the legacy
  events projection); Pi includes the extension's real `codingObserver` run/model/tool spans. The
  normalizer now reads `gen_ai.system_instructions` into the input messages beside
  `gen_ai.input.messages` (as Pydantic AI and GenAI 1.37 emit them). Every preset records its verified/unverified date
  (`2026-12-17`) in `openspans presets` and `docs/destinations.md`; tier 2 smoke jobs, secrets and
  docs now cover all cloud presets (Arize AX, plain Datadog, Weave, MLflow, Traceloop, Laminar,
  Dynatrace, SigNoz, ClickStack, Elastic, Splunk, Axiom, LangWatch, Raindrop and Sentry).
- **Breaking:** hash labels (`redact.with: hash`) use 64 bits (16 hex characters) instead of 32 (8),
  so labels already stored downstream no longer match.
- **Breaking:** `include_only` now filters the resource too, keeping `service.*` and `router.*`.
- **Breaking:** `router::sink::s3::S3Sink::sign_put` returns `Result` and is only for static
  credentials; workload-identity sinks resolve credentials asynchronously at send time.
- **Breaking:** delivery metadata (`received`, passthrough headers and the `ack: delivered` token)
  moved out of `otlp::Span` into an explicit router wrapper (`TrackedSpan`/`Meta`): `otlp::meta`,
  `Span.meta`, `Span::without_ack` and `Ack: Clone` are removed, `Delivery::enqueue_raw` takes
  `Vec<TrackedSpan>`, and `sink::Batch` gains a `headers` field. Cloning a span is now a pure content
  copy with no ack side effects, and tokens are minted only explicitly. Passthrough header groups
  split in delivery for sinks that carry them, each with its own batch headers, outcome, retry and
  idempotency key.
- `truncate` caps span names, status messages, event names and log body fields as well; ingress
  key lookup is constant time.
- `openspans presets` prints whether each preset is verified or unverified; a nightly workflow runs
  the fuzz targets with a small corpus.
- **Breaking:** `logs: true` destinations now apply the transforms of every route/default that names
  them (including `redact.content: drop` and PII patterns) to log attributes and body; log bytes are
  charged to `limits.memory_bytes`, and `encoding: json` and `max_body` are honoured.
  `redact.content: drop` blanks every log body on that destination; `encrypt` covers log
  attributes only. `logs: true` on a destination that is not OTLP is refused at load.
- **Breaking:** tenant and environment are authenticated metadata: `router.*` attributes from the
  payload (on resources, spans, span events and links, and log records) are removed,
  `router.tenant` is always the key's tenant, the key's environment wins over the payload's
  (`deployment.environment` and `deployment.environment.name`), and `x-router-attr-*` cannot set
  them. With `auth: none` there is no tenant: a payload's `router.tenant` is removed and `tenant:`
  conditions never match. A key's `environment: ""` is refused at load. The Helm chart gains
  `networkPolicy.metricsFrom` and `networkPolicy.extraEgress`.
- **Breaking:** off loopback without `server.admin_token`, `/v1/admin/*` and `/v1/debug/*` are refused
  with 403; only `/healthz`, `/readyz` and `/metrics` stay open. The shipped Kubernetes and Helm
  defaults restrict NetworkPolicy egress to DNS and 443 (in-cluster egress opt-in), limit admin
  and metrics ingress to the namespace, and allow 40 s for shutdown.
- **Breaking:** a `webhook` signature covers the bytes sent after gzip; receivers verifying the
  decompressed body must decompress first or keep `gzip: false`.
- **Breaking:** the env-only quick start (`OPENSPANS_DESTINATIONS`) refuses to start without
  `OPENSPANS_KEY`. It listens on every interface, so it relayed anyone's spans to your
  destinations. Set a key (`openssl rand -hex 32`) and send `Authorization: Bearer <key>`, or use a
  config file for open ingest.
- Renamed to **openspans**: the binary, crates (`openspans`, `openspans-core`, `openspans-otlp`), image
  `ghcr.io/openspans/openspans`, Helm chart `openspans`, env vars `OPENSPANS_*` (were
  `TRACES_ROUTER_*`) and `/etc/openspans`. Metric names (`router_*`) and `x-router-*` headers are
  unchanged. 0.1.0 shipped as `traces-router`.
- `genai_1_37` also writes `gen_ai.system`, the provider's name before 1.37, which Raindrop reads.
- A config whose `ingest.passthrough_headers` holds the header `ingest.auth` reads (`authorization`
  under `mode: bearer`, `ingest.auth.header` under `mode: header`) is refused at load. It sent each
  request's ingest key to every destination with its spans. To pass an exporter's `Authorization`
  on, use `mode: header`.

### Fixed

- Apply the retry deadline to each log piece and preserve the log concurrency limit on reload.
- Keep resource and scope schema URLs separate in both encodings and preserve OTLP JSON span drop counts.
- Retry Kafka produce calls independently so confirmed records stay delivered.
- Warn once when a sampler runs out of trace decision slots.
- Verify stored trace IDs in Phoenix during the Compose end-to-end test.
- Count downstream OTLP partial rejections separately (outcome `rejected` in `router_spans_total`
  and `router_logs_total`) and fail affected required delivery waits. A negative or oversized
  rejected count in a reply counts as 0 or the batch size, never more.
- Serialize daily budget charging, and keep fractional USD below $0.000001 (budgets were counted in
  whole millionths).
- Refuse a whole export before fan-out when a matching `block` queue lacks room. The 90% check
  applies only to `block` destinations the export is routed to, so a full queue no longer holds
  back routes that do not name it.
- A request answered 429 by a full `block` queue counts nothing and spends no daily budget: its
  `sampled_out`, `filtered` and unrouted counts, and the cost it charged, are taken back or never
  recorded, so a client's retries cannot exhaust a budget. Stateful samplers (reservoir, adaptive)
  may see the retried spans again.
- An export that can never fit a `block` queue (bigger than the whole empty queue) was silently
  half-dropped with 200; it is now refused whole with 413 (no `Retry-After`) or gRPC
  INVALID_ARGUMENT, which OTLP exporters do not retry, and its spans are counted
  `dropped_overflow` for the destinations it was too large for.
- Payload `router.*` and key-environment attributes are scrubbed from instrumentation scope attributes
  too, for spans and log records.
- Adaptive sampling rolls its window before the sticky trace decision lookup, so remembered traces
  cannot freeze a window or carry old offered spans into the next one.
- `encode_logs_json` groups logs by resource and scope, matching protobuf encoding.
- `truncate` also caps trace state and scope name/version on spans and logs.
- `s3` credentials are one whole set: the config's `access_key`, `secret_key` and `session_token`,
  or else `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN`, never a mix; a
  partial set or a session token that is not a header value is refused at load. An environment
  token is read at start and on reload, not refreshed.
- Transforms reach the instrumentation scope: `redact.attributes`, `include_only`, `rename`,
  `truncate`, `encrypt` and patterns apply to its attributes, and patterns to the scope's name and
  version and a span's trace state. Before, PII in scope attributes passed through every redaction.
- The canonical JSON (webhook, file, stdout, s3) holds `scope`, `trace_state` and `flags`; the OTLP/JSON
  encoder writes a scope's `droppedAttributesCount` and groups by it; the queue's byte weight of a
  span counts its scope and trace state; grouping by resource compares the shared allocation first.
- OTLP spans and logs keep instrumentation scope (name, version, attributes, schema URL), trace
  state and flags in both encodings; encoding groups spans/logs by resource and scope instead of
  repeating the resource per span. `scope.name` reads the real scope; ClickHouse writes `ScopeName`
  and `ScopeVersion`.
- Reload keeps unchanged destinations (queue, breaker, connection, metrics and no stale
  `forget` on a re-added name), applies `shutdown.*` and `limits.memory_bytes` live, refuses
  changes to start-only fields, and does config file/DNS work off the async runtime.
- SIGTERM right after a reload drains old and current states concurrently under one deadline, so
  old queued spans are flushed or counted instead of cut off.
- The rest of the memory budget: `/v1/debug/route` uses the in-flight byte budget and timeout,
  and decoded protobuf/log weight is charged to the budget after decode.
- Passthrough header groups are separate HTTP deliveries with their own outcome, retry and key, so
  a failed second group no longer resends or miscounts the first.
- Logs are routed by rules (tenant, environment, conditions, budget, transforms); `sample` applies to
  spans only, so logs ignore it and never advance a sampler. A log whose routes name no
  `logs: true` destination is counted `unrouted`.
- Reload builds sinks off the runtime, rebuilds a destination that names a TLS file every time (a
  rotated file is re-read), re-asserts the queue and breaker gauges once an old delivery has
  drained, resizes the in-flight budget only when `limits.memory_bytes` changed, and gives way to
  `SIGTERM` at once. Sampler, reservoir, adaptive and budget state reset on every reload.
- Reservoir and adaptive decision maps are hard-capped (65,536 traces, pruned once a second), and
  adaptive counts spans, not traces, so `target_spans_per_sec` holds for multi-span traces.
- Reservoir and adaptive sampling keep the first decision for a trace id for five minutes, so a
  trace is kept whole across a window boundary.
- `router_requests_total{code}` gives 1xx and 3xx their own classes, and HTTP response bodies are
  drained (at most 64 KiB) for connection reuse.
- OTLP/JSON is pre-scanned before `serde_json` builds its tree: nesting depth, value count and the
  decoded size are checked and charged to the memory budget, so adversarial or compressed JSON
  cannot blow past `limits.memory_bytes`. The estimate is what `serde_json::Value` costs (checked
  against measured peak allocation), and the body is charged on top of it.
- A log request answered 429 no longer counts `dropped_overflow`; a log send task that never ran
  gives its queued bytes back.
- `stdout` and `file` destinations warn at start that they carry span content; `file` makes an
  existing file mode 0600 too.
- `openspans test` and `POST /v1/debug/route` show each destination's span after its `map`,
  and list a destination its `map` dropped the span for under `filtered`.
- Releases attach only the binaries, the chart and `SHA256SUMS` (0.1.0 also carried a Docker build record).
- Four presets now match their vendors' docs (read 16 Dec 2026):
  - `axiom` sends to the dataset's edge deployment, `{region}.aws.edge.axiom.co` (`region`:
    `us-east-1`, the default, or `eu-central-1`), not `api.axiom.co`, which Axiom keeps for its other
    APIs. A dataset on the EU edge needs `region: eu-central-1`.
  - `splunk` sends to `ingest.{realm}.observability.splunkcloud.com`. The legacy
    `ingest.{realm}.signalfx.com` still works through `url:`.
  - `datadog` sends `compute_stats: true`: without it Datadog computes no trace metrics for the
    OTLP intake. `headers: {compute_stats: "false"}` turns it off.
  - `datadog_llmobs` sends `dd-llmobs-enabled: true`: `dd-otlp-source: llmobs` alone does not turn
    spans into LLM Observability traces.
  - `arize_ax` sends `arize-space-id` and `authorization` (the key), not the deprecated `space_id`
    and `api_key`.

## [0.1.0] - 2026-12-16

First release: a stateless router for LLM and agent traces.

### Added

- **Ingest**: OTLP/HTTP (protobuf and JSON; gzip, deflate, br, zstd, snappy) and OTLP/gRPC for
  traces and logs; gateway JSON logs for LiteLLM, Kong, OpenRouter Broadcast, untrace and a generic
  field map; bearer or header keys per tenant with rate limits and CIDR allow-lists;
  `passthrough_headers`; `x-router-attr-*` headers.
- **Routing**: `when` conditions over attributes and a normalized GenAI view (GenAI semconv,
  OpenInference, OpenLLMetry, Langfuse, Vercel AI SDK, Logfire); `all` and `first` modes; a default
  route.
- **Sampling**: rate, per session, reservoir, adaptive, A/B salt and offset, daily cost budget.
- **Transforms**: content drop, attribute redaction, built-in PII patterns (mask, hash, remove),
  `include_only`, truncate, set, rename, delete, field encryption, cost, tenant and route enrichment.
- **Mappings**: `langfuse`, `openinference`, `genai_1_37`, `genai_legacy`, `genai_only`.
- **Destinations**: 27 OTLP presets (Langfuse, Phoenix, Arize AX, LangSmith, Braintrust, Opik, Weave,
  MLflow, Logfire, Traceloop, Laminar, Datadog, Honeycomb, Grafana Cloud, New Relic, Dynatrace,
  SigNoz, ClickStack, Elastic, Splunk, Axiom, Jaeger, Tempo, OTel Collector, LangWatch, Sentry,
  Datadog LLM Observability), `webhook` (Slack, Discord, PagerDuty presets; HMAC signing; mTLS),
  `kafka`, `nats`, `s3`, `clickhouse`, `elasticsearch`, `opensearch`, `posthog`, `stdout`, `file`.
- **Delivery**: bounded per-destination queues with overflow policies, batching, body splitting,
  retry with backoff and `Retry-After`, circuit breaker, failover, dead letter, `ack: delivered`
  with `required` destinations, SSRF guard, graceful drain.
- **Operations**: Prometheus metrics, `/healthz`, `/readyz`, admin API, hot reload (file change or
  `SIGHUP`), `${env:}`, `${file:}` and `${secret:}` references, CLI (`run`, `check [--probe]`,
  `test`, `presets`, `version`), quick start from `OPENSPANS_DESTINATIONS`.
- **Packaging**: static musl binaries (x86_64, aarch64) with Kafka and NATS included, a distroless
  image, Compose demo and e2e, Kubernetes manifests, a Helm chart; releases cut from Actions
  (`cut-release`: bump, tag, publish), notes from this file.

### Not yet

`trace_scope: trace` and tail sampling, a recording proxy receiver, native-API sinks other than
PostHog, further transports (Pub/Sub, Kinesis, SQS, GCS, Azure), the APISIX log converter, OTLP/gRPC
egress. See [docs/PLAN.md](docs/PLAN.md).
