# Routing, sampling, transforms and mappings

A span goes through four steps, all stateless:

1. **Route.** Each route's `when` is checked against the span. In `mode: all` (the default) a
   span goes to the union of the destinations of every route it matches; in `mode: first`, to
   the first matching route's. A span no route matches goes to `routing.default`, or is dropped
   and counted in `router_spans_unrouted_total`. `default` is only for spans **no** route
   matched, also in `mode: all`; to send every span somewhere as well, add a route with `when: {}`.
2. **Sample.** A route's `sample` and `budget` decide whether the span is kept for that route.
   Drops are counted per destination (`sampled_out`, `filtered`).
3. **Transform.** The named `transforms` of every route that sent the span to a destination are
   merged (the strictest of each) and applied to a copy for that destination. Another
   destination of the same span gets it as received.
4. **Map.** The destination's `map` rewrites the span into the dialect it reads.

```yaml
transforms:
  safe:
    redact: { patterns: [email, phone, credit_card, ssn, iban, ip, api_key, jwt, private_key, secret, url_password, home_path], with: hash, key: "${secret:pii_key}" }
    user_identity: drop
  priced:
    enrich: { cost: true, tenant: acme, route: true }
destinations:
  langfuse: { preset: langfuse, region: eu, public_key: "${env:LF_PK}", secret_key: "${secret:lf_sk}", map: langfuse }
  llmobs:   { url: https://llmobs.internal.example.com/v1/traces, headers: { x-api-key: "${secret:llmobs}" }, map: genai_only }
routing:
  mode: all
  default: { to: [llmobs] }              # also takes `transforms: [...]`
  routes:
    - name: prod-gpt
      when: { model: "gpt-*", environment: production }
      sample: { mode: per_session, rate: 0.25 }
      budget: { cost_usd_per_day: 50 }
      transforms: [safe, priced]
      to: [langfuse]
```

## Conditions (`when`)

A condition is a map. Several keys mean `all`. Combine with `all: [...]`, `any: [...]` and
`not: {...}`. A bad condition (an unknown field, an operator that takes another value, a regex
that does not compile) stops the router at load, naming the key.

### Fields

| Field | Reads |
|---|---|
| `span.K`, `resource.K` | an attribute of the span, or of its resource |
| `K` (bare) | the span's attribute `K`, else the resource's |
| `name`, `kind`, `status` | the span's name; `internal`, `server`, `client`, `producer`, `consumer`; `unset`, `ok`, `error` |
| `duration_ms` | end minus start, in milliseconds |
| `tenant` | the authenticated key's tenant (ingest); for offline route tests, the `router.tenant` attribute. With `auth: none` there is no tenant: a payload's `router.tenant` is removed, so `tenant:` conditions never match |
| `environment` | the key's environment when it has one, else the payload's `deployment.environment.name` / `deployment.environment` |
| `scope.name` | the span's instrumentation scope name (fallback: the `otel.scope.name` attribute) |
| `genai.operation`, `genai.provider`, `genai.request_model`, `genai.response_model`, `genai.input_tokens`, `genai.output_tokens`, `genai.cost_usd`, `genai.conversation_id`, `genai.agent_name`, `genai.tool_name`, `genai.has_content`, `genai.error`, `genai.error_type`, `genai.error_code`, `genai.convention` | the normalized view of the call (below) |
| `tags.K` | a tag (below) |
| `model`, `cost`, `error`, `latency_ms` | shorthands (as in untrace): `model` is the request or response model, `cost` is `genai.cost_usd`, `error` is `genai.error`, `latency_ms` is `duration_ms`. They shadow attributes of that name: write `span.model` for such an attribute |

### Operators

A bare value is equality. A map takes one or more of (all must hold):

| Operator | Meaning |
|---|---|
| `equals: v`, or `v` | equal (numbers compare as numbers; a string never equals a number) |
| `in: [a, b]` | one of |
| `glob: "gpt-4*"` | `*` any run, `?` any one character |
| `regex: "^/v1/"` | unanchored regular expression, compiled once at load, each alone |
| `exists: true \| false` | the field is (not) there |
| `gt`, `gte`, `lt`, `lte: n` | numeric comparison (a numeric string counts) |
| `contains: v` | a string contains the text; a list contains the element |

### The normalized view (`genai.*`)

Computed once per span, only if a condition or sampler reads it, from whichever convention wrote
the span. The span is never rewritten by reading it.

| Convention | Recognised by | Names read |
|---|---|---|
| GenAI semconv ≥ 1.37 | `gen_ai.input.messages` | `gen_ai.operation.name`, `gen_ai.provider.name`, `gen_ai.request.model`, `gen_ai.response.model`, `gen_ai.usage.input_tokens` / `output_tokens`, `gen_ai.conversation.id`, `gen_ai.agent.name`, `gen_ai.tool.name`, `gen_ai.input.messages`, `gen_ai.output.messages` |
| GenAI semconv ≤ 1.36 | `gen_ai.prompt.N.*`, `gen_ai.*.message` events | `gen_ai.system`, `gen_ai.usage.prompt_tokens` / `completion_tokens`, `gen_ai.prompt.N.role` / `content`, `gen_ai.completion.N.*`, events `gen_ai.system.message`, `gen_ai.user.message`, `gen_ai.assistant.message`, `gen_ai.tool.message`, `gen_ai.choice` |
| OpenInference | `openinference.*`, `llm.model_name` | `openinference.span.kind`, `llm.model_name`, `llm.provider`, `llm.token_count.prompt` / `completion`, `llm.input_messages.N.message.*`, `llm.output_messages.N.message.*`, `input.value`, `output.value`, `llm.cost.total`, `session.id`, `tool.name`, `tag.tags` |
| OpenLLMetry / Traceloop | `traceloop.*`, `llm.usage.*` | `llm.request.type`, `traceloop.span.kind`, `traceloop.entity.*`, `llm.usage.prompt_tokens`, `gen_ai.prompt.N.*` |
| Langfuse | `langfuse.*` | `langfuse.observation.type` / `model.name` / `usage_details` / `cost_details` / `input` / `output`, `langfuse.session.id`, `langfuse.trace.tags` |
| Vercel AI SDK | `ai.model.*`, `ai.operationId` | `ai.model.id`, `ai.model.provider`, `ai.usage.promptTokens` / `completionTokens`, `ai.prompt.messages`, `ai.response.text`, `ai.telemetry.metadata.sessionId` |
| Logfire / Pydantic AI | `logfire.*`, `events` | `gen_ai.*` plus the `events` and `all_messages_events` lists |
| Pi, Pi Durable | span names `pi.coding.*`, `pi.durable.*` | the span name (run, model, tool), `provider`, `model`, `gen_ai.response.model`, `tool.name`, `outcome`, `stop` |

Pi's tokens and cost are metrics, not span attributes, so `genai.input_tokens` and
`genai.cost_usd` are absent for `@leocavalcante/pi-otel` spans; `@runtypelabs/pi-otel` writes
GenAI semconv spans. `pi.durable.*` spans have no operation but count as part of the agent's work,
so `genai_only` keeps them.

Gemini CLI writes log records, not spans; the logs receivers handle them, not this. Claude Code
writes both, and its spans are read as GenAI semconv.

Cached input tokens are read too, and `genai.input_tokens` includes them:

| Convention | Cache read and write | In the source's input count? |
|---|---|---|
| GenAI semconv, Claude Code, Pydantic AI | `gen_ai.usage.cache_read.input_tokens`, `cache_write.input_tokens` or `cache_creation.input_tokens` | [yes](https://github.com/open-telemetry/semantic-conventions-genai/blob/main/model/gen-ai/registry.yaml) |
| OpenLLMetry, Strands | the same, or `gen_ai.usage.cache_read_input_tokens`, `cache_creation_input_tokens` or `cache_write_input_tokens` | yes, but not in older Strands versions for Anthropic |
| OpenInference | `llm.token_count.prompt_details.cache_read`, `cache_write` | [yes](https://github.com/Arize-ai/openinference/blob/main/spec/spans/llm.md) |
| Vercel AI SDK v6 | `ai.usage.inputTokenDetails.cacheReadTokens`, `cacheWriteTokens` | yes |
| Langfuse `usage_details` | `cache_read_input_tokens`, `input_cached_tokens` or `input_cache_read`; `cache_creation_input_tokens`, `input_cache_creation` or `input_cache_write` | [no](https://langfuse.com/docs/observability/features/token-and-cost-tracking), so they are added to it |

More cached tokens than input tokens means the input count leaves them out, whatever the convention
says, so they are added to it. A source that leaves them out and reports fewer of them than input
tokens cannot be told apart: its `genai.input_tokens` and cost are too low.

The Vercel AI SDK v5's `ai.usage.cachedInputTokens` is not read: whether its input count includes
it depends on the provider.

Details: `has_content` is whether the span's input or output holds anything that was said, as messages
or as data; `error` is the span's status or an `error.type`; `error_code` is `error.code`, else an
HTTP status of 400 or more; `cost_usd` is the cost the span states (`gen_ai.usage.cost`,
`llm.cost.total`, Langfuse's `cost_details`, `cost_usd` on a `claude_code.llm_request` span),
else tokens times the price table (below), else absent. `conversation_id` is
`gen_ai.conversation.id`, else `session.id`.

**Tags** are read from `untrace.tags.<k>` (tag `k` with that value), `langfuse.trace.tags` and
`tag.tags` (a list of names; each is tag `name` with value `true`) and `tag.<k>`.
`tags.team: search` or `tags.beta: true`.

### Coming from untrace

| untrace | here |
|---|---|
| `model: "gpt-4*"` | the same (a glob when it has `*` or `?`; also matches the response model) |
| `environment: production` | the same |
| `cost: "> 0.10"` | the same (`genai.cost_usd`); or `genai.cost_usd: { gt: 0.1 }` |
| `latency_ms: "> 5000"` | the same (`duration_ms`) |
| `error: true`, `error: { code: 429 }`, `error: { type: timeout }` | the same |
| `tags.team: search` | the same |
| `AND` / `OR` | `all` / `any` (and `not`) |
| first match wins | `routing.mode: first` |
| `sampling: { rate: 0.1 }` | `sample: { rate: 0.1 }` |
| `sampling: { rate, group: A \| B }` | `sample: { rate: 0.5, salt: exp1 }` and `{ rate: 0.5, salt: exp1, offset: 0.5 }`: disjoint halves |
| reservoir (`max_traces_per_hour`) | `sample: { mode: reservoir, traces: 1000, window: 1h }` |
| `target_cost` per day | `budget: { cost_usd_per_day: 50 }` |
| `redact: [fields]`, `include_only: [fields]` | `redact: { attributes: [..] }`, `include_only: [..]` |
| PII `redactionMethod: hash \| mask \| remove`, `customPatterns`, `allowlist` | `redact: { with: hash \| mask \| remove, patterns: [{ name, pattern }], allow: [regex] }` |
| `fieldEncryption` | `encrypt: { fields: [..], key: ${secret:k} }` |

An untrace rule such as

```yaml
rules:
  - name: expensive-gpt
    conditions: { model: "gpt-4*", environment: production, cost: "> 0.10" }
    sampling: { rate: 0.5 }
    destinations: [langfuse, datadog]
    transform: { redact: [user.email] }
```

becomes

```yaml
transforms:
  drop-email: { redact: { attributes: [user.email] } }
routing:
  mode: first
  routes:
    - name: expensive-gpt
      when: { model: "gpt-4*", environment: production, cost: "> 0.10" }
      sample: { rate: 0.5 }
      transforms: [drop-email]
      to: [langfuse, datadog]
```

## Sampling

`sample` is per route, and applies to spans only: logs that match a route are delivered whatever it
samples (a log sees attributes, resource, tenant and environment in `when`; status, duration and
`gen_ai` fields are defaults). Trace-wholeness of reservoir and adaptive holds for up to 65,536
traces per 5 minutes per sampler; past that, new traces' spans get the stateless per-span decision
until entries expire. Adaptive counts every offered span, not traces. Every mode is deterministic from the span where it can be, so replicas and
routes keep or drop a trace the same way.

| `mode` | Keys | Decided by | State |
|---|---|---|---|
| `rate` (default) | `rate` 0 to 1 | the trace id's last 8 bytes (W3C's random part) | none; a lower rate keeps a subset of a higher one's |
| `per_session` | `rate` | a hash of `genai.conversation_id` (else `session.id`, else the trace id) | none; a whole conversation is kept or dropped |
| `reservoir` | `traces`, `window` (default 1h) | the first N traces of each window; a kept trace stays kept | in memory, per replica |
| `adaptive` | `target_spans_per_sec`, `window` (default 10s) | a rate set each window from what the route was offered | in memory, per replica |

Reservoir, adaptive and budget state is per replica: N replicas keep or spend up to N times the
configured amount; `rate` and `per_session` are stateless and consistent across replicas.

`salt` mixes the hash (independent experiments); the same salt with complementary `offset`s makes
disjoint splits. Each reservoir and adaptive sampler remembers up to 65,536 trace decisions
for five minutes per replica. While full, it logs `sampler decision cache full` once per
saturation episode. Existing entries stay sticky. New traces can change decisions across
window boundaries until expired entries free space.
`budget: { cost_usd_per_day: N }` stops the route once the day's cost of what it
sent passes N, until 00:00 UTC (a span that crosses N is still sent). The cost is `genai.cost_usd`
(stated, else priced). Admission and charging happen together per route, in floating-point USD
including fractions of a microdollar. Reservoir, adaptive and budget are per replica: N replicas keep up to N
times as much. Spans a sampler drops count as `sampled_out`; a spent budget counts as `filtered`.

`routing.trace_scope: trace` (a bounded buffer that routes a whole trace, which tail sampling and
ancestor-keeping filters need) is planned and refused at load for now; `span` is the default.

Sampler, reservoir and adaptive state and the daily budget reset on every reload.

## Transforms

One named transform may hold any of these. The order they are applied in: `include_only`,
deletions, `rename`, `set`, enrichment, pattern redaction, `truncate`, `encrypt`.

| Key | What |
|---|---|
| `redact.content: drop` | keeps only what is known not to be content, so a field nobody has heard of goes. Of the attributes of the span, its events, links and scope (and of a log record), a number or boolean stays (tokens, cost, timing, flags) unless its name says it was said (`output.value`, `gen_ai.tool.call.result`); any other value stays only under a [known metadata name](#what-content-drop-keeps) or one that `redact.keep` lists. The status message and every log body are blanked, and of a name (the span's, an event's, a log's) stays [what is known](#what-content-drop-keeps). The resource stays, but for the content fields we know of and the command line (`process.command*`, `process.title`, `container.command*`), which can hold a prompt |
| `redact.keep: [a, b.*]` | with `content: drop`, attributes of your own that stay too (names or globs, as the span arrives with them, before `rename`). Refused at load without `content: drop` |
| `redact.attributes: [a, b.*]` | removes attributes by name or glob from the span, events, links, scope and resource |
| `redact.patterns: [...]` | hides matches in every string of the span (attributes at any depth, events, links, scope, resource, name, status message, trace state). An entry is a built-in name, a regex, or `{ name, pattern }` |
| `redact.allow: [regex]` | a match that one of these matches is never hidden |
| `redact.with` | `mask` (`[REDACTED]`), `hash` (`[EMAIL:ab12cd34c6d70877]`: the first 8 bytes of an HMAC-SHA256 under `key`, stable, so joins work), `remove` (nothing) |
| `include_only: [a, b.*]` | keeps only these attributes of the span, events, links, scope and resource; the resource also keeps `service.*` and `router.*` |
| `truncate: { max_bytes: n }` | cuts every string attribute (and the span name, status message, trace state, scope name/version, event names and log body/event fields) at n bytes (on a character boundary), appending `…[truncated k]` |
| `set: { k: v }` | sets span attributes (a string, number or boolean) |
| `rename: { old: new }` | renames attributes |
| `delete: [a, b.*]` | removes attributes, as `redact.attributes` |
| `user_identity: drop` | removes `user.*` and `enduser.*` |
| `encrypt: { fields: [..], key: ${secret:k} }` | AES-256-GCM on those attributes of the span, events and scope (not links or resource); the value becomes `enc:v1:` and the base64 of nonce and ciphertext. The key is 32 bytes as base64 (`openssl rand -base64 32`). Lists and maps are encrypted as their JSON text. On log records it covers the attributes only, not the body |
| `enrich.cost: true` | `gen_ai.usage.cost` from tokens times the price table, where the span states none |
| `enrich.tenant: acme` | `router.tenant` |
| `enrich.route: true` | `router.route`: the names of the routes that sent the span there |

### What `content: drop` keeps

The text of these stays: a model, a provider, an operation, an id, a finish reason, the name or type
of an agent, tool or error, a session, conversation or user id, in the name each convention gives it
(GenAI semconv, OpenInference, OpenLLMetry, Langfuse, LangSmith, Weave, the Vercel AI SDK, Pydantic
AI, Logfire, Pi, Claude Code), and `service.*`, `telemetry.*`, `deployment.*`, `host.*`, `os.*`, `cloud.*`, `k8s.*` and
the host, method and route of an HTTP, RPC or database call. A trace, workflow or entity name
(`langfuse.trace.name`, `traceloop.*.name`) can hold a task, so it is cut as a span's name is
(below). The whole list is `METADATA` in
[`transform.rs`](https://github.com/openspans/openspans/blob/main/crates/router/src/transform.rs).

What could hold content is not on it, so it goes: tags and metadata maps (`langfuse.trace.tags`,
`tag.tags`, `metadata`, `ai.telemetry.metadata.*`, `traceloop.association.properties.*`), URLs,
queries, file paths, error messages and stack traces, and your own string attributes, a number sent as
text included. Name the ones you need:

```yaml
transforms:
  no-content:
    redact: { content: drop, keep: [team, app.*, langfuse.trace.tags] }
```

A tool may return a bare `184250`, so a number or boolean goes too where its name is a content field
we know of (`CONTENT` in the same file) or ends in a word such as `input`, `output`, `result`,
`response`, `message` or `error`. One under any other name stays, so remove what your application
should not send (`redact.attributes: [customer.balance]`).

Some SDKs name a span after a task or a log message (OpenLLMetry does for CrewAI). So the first word
of a span's, event's or log's name stays, and the rest only if an attribute that stays has the same
text: `chat gpt-4o` and `invoke_agent support` are whole, `Write to Jane` is `Write [REDACTED]`. A
first word with anything but ASCII letters, digits and `._-:/[]{}` is `[REDACTED]` too. If you
choose your span names yourself, `keep: [name]` leaves them as they are.

Conditions, sampling, budgets and cost read the span as it arrived, so they work the same on
dropped attributes. A failover or a dead letter gets no content either, if any route to it drops
content ([destinations](destinations.md)).

A transform is idempotent (applying it again changes nothing), unless `rename` takes an attribute
out of `keep`. Redaction leaves no match behind in
any field a destination receives. Content inside a JSON string (a message body) is redacted like
any string.

When several routes send a span to one destination their transforms merge: content drops if any
drops, and `keep` is what every transform that drops it lists; patterns and attributes are unioned,
`remove` beats `mask` beats `hash`, `include_only` is the intersection, `truncate` the smallest,
`set`/`rename` the later route's. **Two transforms that
hash with different keys, or encrypt with different keys, for one destination are refused at
load**: pick one key. So a second route to the same destination cannot bring back what another
route's transform removes: to send the error messages `content: drop` blanks to an error tracker,
make it a destination of its own.

### PII patterns

| Name | Finds | Check |
|---|---|---|
| `email` | `local@domain.tld` | |
| `phone` | `+` and international digits; `(415) 555-2671`; `415-555-2671` | at least 7 digits |
| `credit_card` | 13 to 19 digits, spaces or dashes allowed, other digits beside it too | Luhn; not after a decimal point; not a time in milliseconds or less (starts with 1, unless it has 15 digits) |
| `ssn` | `123-45-6789` | no `000`, `666`, `9xx` area, no `00` group, no `0000` serial |
| `iban` | country, two digits, up to 30 characters | mod 97 |
| `ip` | IPv4 and IPv6 | parses as an address; not part of a longer word (`StatusCode::FORBIDDEN`) |
| `api_key` | `sk-…`, `sk-ant-…`, `sk-proj-…`, `AKIA…`, `ASIA…`, `ghp_…` (also `gho_`, `ghu_`, `ghs_`, `ghr_`), `github_pat_…`, GitLab `glpat-…`, Slack `xox?-…`, `xapp-…` and webhook URLs, Google `AIza…` and `GOCSPX-…`, Hugging Face `hf_…`, Groq `gsk_…`, `npm_…`, `pypi-…`, Stripe `sk_live_…`, `rk_…` and `whsec_…`, SendGrid `SG.…`; and those of xAI, Perplexity, Replicate, Tavily, LangSmith, Databricks, Supabase, Shopify, DigitalOcean, Docker, Linear, Notion, Atlassian, Vault, Doppler, Grafana, New Relic, Sentry, Fly.io, age, Telegram and Discord webhooks | |
| `jwt` | `eyJ….….…`, or `eyJ….eyJ…` cut short | |
| `private_key` | a PEM private key, whole, or what is there of one a tool cut short | |
| `secret` | a value known by what is before it: a name (`DB_PASSWORD=…`, `"apiKey": "…"`, `client_secret: …`), a flag (`--password …`, `["--password", "…"]`), a header (`Authorization`, `Cookie`, `Bearer …`), `-u user:…`, `mysql -p…`, `sshpass -p …`; a name before its value (`{"name": "DB_PASSWORD", "value": "…"}`, `<password>…</password>`); `.netrc`, npm's and Docker's `auth`; what signs a link (`X-Amz-Signature`, `sig=`); and the whole value of an attribute or map entry with such a name (`db.password`, `http.request.header.authorization`) | not a reference, a type or code (below) |
| `url_password` | the password in `scheme://user:password@host` | not a reference |
| `home_path` | the account name in `/home/…`, `/Users/…`, `C:\Users\…` | not `runner`, `root`, `ubuntu`, `Shared` and other names that are nobody's |

`secret`, `url_password` and `home_path` hide the value only: `DB_PASSWORD=[REDACTED]`,
`postgres://app:[REDACTED]@db/app`, `/home/[REDACTED]/app`. With `remove` they write `[REDACTED]`
too, since taking the value out would join its name to the text that follows. For `secret`, a value
written without quotes counts from 6 characters (4 after a flag), a value under a name counts when
it is text or a whole number of 4 digits or more, and `token` counts only as part of a longer name (`access_token`) or
before a `=`: alone it is also what a model reads and writes. An unquoted value ends at a space, a
quote, `` ` ``, `&`, `;`, `<`, `>`, `{`, `}` or `\`: quote a password that has one of these.

What is not a secret stays: a reference (`${DB_PASSWORD}`, `$TOKEN`, `<your-key>`, `{{ .Values.x }}`,
but not the default in `${PW:-hunter2}`), a type or a call in code (`password: string`,
`os.getenv("X")`, `api_key=api_key`, `req.body.password`), and a name about a model's tokens (`eos_token`, `time_to_first_token`,
`input_cost_per_token`).

A secret that `secret` or `url_password` found is then hidden **everywhere in the same span or log
record**, with the same hash, so a password read from a file is also gone from the sentence that
repeats it, even if the attribute it was read from is deleted. That is for values of 8 to 256
characters with a letter and a digit (`postgres` is a password too, and a word), and for the first
1,000 of a record. It is hidden inside longer words and ids too. Names you or the resource give
(the service's name, namespace, version and instance, `enrich.tenant`, routes, `set`) are never taken for a repeat. The router keeps nothing
between records, so another span that repeats it bare still holds it; nor does it look for secrets in
what `content: drop` removes, or for a repeat that is URL-encoded or base64-encoded.

Text that is JSON in a string is read as it is, at any depth, and is still JSON afterwards: a number
that is hidden there becomes a string. The
patterns run in a set order, whatever order they are written in: `private_key`, `api_key` and `jwt`,
then `secret`, `url_password` and `home_path`, then the others and your own. A value is hidden under
its attribute's name before `rename` changes that name.

No pattern knows a company, a customer or a project when it sees one. Name yours:

```yaml
patterns: [api_key, secret, {name: customer, pattern: "(?i)\\b(acme|globex)\\b"}]
```

Patterns are heuristics: they find what looks like the thing, and miss what is written another
way (names, addresses, a card number split in words, a password told in a sentence). Redaction is a
safety net, not a guarantee about content; to keep content out of a destination, drop it
(`content: drop`), and where it must never leave, list what may with `include_only`.

### The price table

`enrich.cost` and `genai.cost_usd` use a built-in table of about 90 models (OpenAI, Anthropic,
Google, Mistral, Meta, DeepSeek): USD per 1M tokens of input, output, cache read and cache write.

A table entry matches its model name exactly, or followed by a version or date suffix
(`-latest`, `-20250929`, `@20250929`, `-2024-08-06`, `-0613`, `-001`, `-v1:0`), after any
`vendor/` prefix. A Llama entry matches with any suffix after a `-` (`llama-3.3-70b-versatile`),
because each host ends the name its own way. Any other name has no cost: a newer model is never
billed as an older one. The model is the one that answered (`genai.response_model`), or the one
asked for where the span does not name it, or where only that one has a price in `routing.prices`.

It is dated (`cost::TABLE_AS_OF`, 2026-12) and approximate: list prices change. **Check it against
the vendors' pages before you rely on a figure for billing.** It does not model:

- higher rates for long prompts (Claude Haiku 5.5 over 100,000 tokens costs five times the table's
  figure), batch, flex or priority tiers, regions, or audio and image tokens;
- time of day (DeepSeek is priced at its peak rate);
- introductory prices with an announced end (Gemini Flash and Gemini 4 cache writes are priced at
  their January 2027 rates);
- longer cache writes (1 hour at Anthropic, 12 hours at OpenAI) or cache storage.

Override or add a model. Here the key is a model-name prefix, and it wins over a table entry no
longer than it:

```yaml
routing:
  prices:
    gpt-4o: { input: 2.0, output: 8.0, cache_read: 1.0, cache_write: 2.0 }   # per 1M tokens
    my-finetune: { input: 3.0, output: 6.0 }
```

`cache_read` and `cache_write` are optional. Without them a cache read costs the input price and a
cache write twice the input price, so neither is understated; where your vendor charges nothing
extra for writes, set `cache_write` to the input price. An override replaces the whole entry.

A cost the span states is never replaced.

## Mappings (`destinations.<name>.map`)

A mapping runs after the transforms. It keeps every attribute it does not convert, and leaves a
span that is not a GenAI call alone (except `genai_only`). A call already in the destination's
dialect keeps its own message content.

| `map` | For | Writes |
|---|---|---|
| `none` (default, unless a preset sets one) | any OTLP backend | the span as received |
| `genai_1_37` | newer GenAI readers, Raindrop (the `raindrop` preset's default) | `gen_ai.input.messages`, `gen_ai.output.messages` (JSON, `parts`), `gen_ai.operation.name`, `gen_ai.provider.name` and its name before 1.37, `gen_ai.system` (Raindrop reads it), models, tokens (cached ones as `gen_ai.usage.cache_read.input_tokens` and `cache_creation.input_tokens`), `gen_ai.usage.cost`, `gen_ai.conversation.id`, agent and tool names, a tool span's `gen_ai.tool.call.arguments` and `.result` |
| `genai_legacy` | older readers | `gen_ai.prompt.N.*`, `gen_ai.completion.N.*`, the `gen_ai.*.message` and `gen_ai.choice` events, `gen_ai.system`, token counts under both names, cached ones as `gen_ai.usage.cache_read_input_tokens` and `cache_creation_input_tokens` |
| `openinference` | Phoenix, Arize | `openinference.span.kind`, `llm.model_name`, `llm.provider`, `llm.token_count.*`, `llm.input_messages.N.*`, `llm.output_messages.N.*`, `input.value`, `output.value`, `session.id`, `tag.tags` |
| `langfuse` | Langfuse | `langfuse.observation.type` (generation, span, tool, agent, embedding), `.model.name`, `.usage_details` (cached tokens as `input_cache_read` and `input_cache_creation`, not in `input`), `.cost_details`, `.input`, `.output`, `.level` and `.status_message` on errors, `langfuse.session.id`, `langfuse.user.id`, `langfuse.trace.name` (root spans), `langfuse.trace.tags` |
| `genai_only` | Datadog LLM Observability, Braintrust | keeps spans that are part of an LLM call or an agent's work (an operation, model, provider, agent or tool name) and drops the rest, counted as `filtered`. Spans that are children of a kept span are not kept until `trace_scope: trace` exists |

Each mapping keeps the models, token counts (cached ones included), operation, provider (Langfuse
has no field for it) and conversation id, and of every message its role, text, tool calls (id, name,
arguments) and tool results. This is tested on tool-calling traces captured from OpenTelemetry's OpenAI
instrumentation, OpenInference, OpenLLMetry, Pydantic AI and the Vercel AI SDK. In `openinference`
and `langfuse`, a tool span's arguments and result become its input and output.

An input or output is read as messages only if it is plain text or has a message's `role`, a known
part `type`, or a `messages` or `prompt` wrapper. Any other value is data: it moves whole or stays
where it was.

A mapping writes the messages of the first source that has any, and removes only the sources that
say nothing more. These stay where they were:

- A second list of messages that says something the first does not.
- A wrapper with other keys beside its messages: an agent's state (LangGraph), or the whole request
  OpenInference puts in `input.value`. It stays whole, so its messages are in the span twice.

What a dialect has no field for:

- A message's other parts (an image, reasoning) go along as the source's JSON: among the parts of
  `genai_1_37`, in the content for `genai_legacy` and `langfuse`, under `message.contents` for
  `openinference`. So do Bedrock's `toolUse` and `toolResult` and Gemini's `functionCall` and
  `functionResponse`: they arrive as JSON parts, not as tool calls.
- A tool span's arguments and result stay under their source's names in `genai_legacy`, which has
  none for them.
- Other fields of a message, a call or a result, such as `name`, `finish_reason` and Anthropic's
  `is_error`, are dropped when a mapping rewrites a side that was not already in the
  destination's dialect.
