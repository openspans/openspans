---
title: How a span flows
description: The path of a span through OpenSpans, from receiver to destination - receive, normalize, route, sample, transform, map, queue, batch and send.
---

Every span takes the same path through the router. The first steps happen once per span; from
routing on, the span is handled separately for each destination it is going to, so what one
destination gets never depends on another.

<figure class="os-figure">
<svg viewBox="0 0 740 330" role="img" aria-labelledby="flow-title" font-family="var(--sl-font)" font-size="12" text-anchor="middle">
  <title id="flow-title">Sources send to the receivers; each span is normalized and routed once, then sampled, transformed, mapped, queued, batched and sent separately for each destination.</title>
  <defs>
    <marker id="arrow" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse">
      <path d="M0 0L10 5L0 10z" fill="var(--sl-color-gray-3)"/>
    </marker>
  </defs>
  <g>
    <rect x="10" y="16" width="140" height="92" rx="10" fill="var(--sl-color-gray-6)" stroke="var(--sl-color-gray-5)"/>
    <text x="80" y="44" fill="var(--sl-color-white)" font-weight="600" font-size="14">Sources</text>
    <text x="80" y="66" fill="var(--sl-color-gray-3)">OTLP/HTTP</text>
    <text x="80" y="82" fill="var(--sl-color-gray-3)">OTLP/gRPC</text>
    <text x="80" y="98" fill="var(--sl-color-gray-3)">gateway JSON logs</text>
    <path d="M150 62H177" stroke="var(--sl-color-gray-3)" stroke-width="1.5" fill="none" marker-end="url(#arrow)"/>
    <rect x="180" y="16" width="130" height="92" rx="10" fill="var(--sl-color-gray-6)" stroke="var(--sl-color-gray-5)"/>
    <text x="245" y="44" fill="var(--sl-color-white)" font-weight="600" font-size="14">Receive</text>
    <text x="245" y="66" fill="var(--sl-color-gray-3)">auth, limits</text>
    <text x="245" y="82" fill="var(--sl-color-gray-3)">decode</text>
    <text x="245" y="98" fill="var(--sl-color-gray-3)">429 when full</text>
    <path d="M310 62H337" stroke="var(--sl-color-gray-3)" stroke-width="1.5" fill="none" marker-end="url(#arrow)"/>
    <rect x="340" y="16" width="130" height="92" rx="10" fill="var(--sl-color-gray-6)" stroke="var(--sl-color-gray-5)"/>
    <text x="405" y="44" fill="var(--sl-color-white)" font-weight="600" font-size="14">Normalize</text>
    <text x="405" y="66" fill="var(--sl-color-gray-3)">the genai.* view</text>
    <text x="405" y="82" fill="var(--sl-color-gray-3)">of every</text>
    <text x="405" y="98" fill="var(--sl-color-gray-3)">convention</text>
    <path d="M470 62H497" stroke="var(--sl-color-gray-3)" stroke-width="1.5" fill="none" marker-end="url(#arrow)"/>
    <rect x="500" y="16" width="140" height="92" rx="10" fill="var(--sl-color-gray-6)" stroke="var(--sl-color-gray-5)"/>
    <text x="570" y="44" fill="var(--sl-color-white)" font-weight="600" font-size="14">Route</text>
    <text x="570" y="66" fill="var(--sl-color-gray-3)">each route's when</text>
    <text x="570" y="82" fill="var(--sl-color-gray-3)">mode: all | first</text>
    <text x="570" y="98" fill="var(--sl-color-gray-3)">else default</text>
  </g>
  <g stroke="var(--sl-color-gray-3)" stroke-width="1.5" fill="none">
    <path d="M570 108V122H10V278"/>
    <path d="M10 178H21" marker-end="url(#arrow)"/>
    <path d="M10 278H21" marker-end="url(#arrow)"/>
  </g>
  <text x="290" y="140" fill="var(--sl-color-accent)" font-weight="600">then, for each destination the routes name</text>
  <g>
    <rect x="24" y="150" width="86" height="56" rx="8" fill="var(--sl-color-gray-6)" stroke="var(--sl-color-gray-5)"/>
    <text x="67" y="174" fill="var(--sl-color-white)" font-weight="600">Sample</text>
    <text x="67" y="192" fill="var(--sl-color-gray-3)">rate, budget</text>
    <path d="M110 178H117" stroke="var(--sl-color-gray-3)" stroke-width="1.5" fill="none" marker-end="url(#arrow)"/>
    <rect x="120" y="150" width="96" height="56" rx="8" fill="var(--sl-color-gray-6)" stroke="var(--sl-color-gray-5)"/>
    <text x="168" y="174" fill="var(--sl-color-white)" font-weight="600">Transform</text>
    <text x="168" y="192" fill="var(--sl-color-gray-3)">redact, drop</text>
    <path d="M216 178H223" stroke="var(--sl-color-gray-3)" stroke-width="1.5" fill="none" marker-end="url(#arrow)"/>
    <rect x="226" y="150" width="76" height="56" rx="8" fill="var(--sl-color-gray-6)" stroke="var(--sl-color-gray-5)"/>
    <text x="264" y="174" fill="var(--sl-color-white)" font-weight="600">Map</text>
    <text x="264" y="192" fill="var(--sl-color-gray-3)">dialect</text>
    <path d="M302 178H309" stroke="var(--sl-color-gray-3)" stroke-width="1.5" fill="none" marker-end="url(#arrow)"/>
    <rect x="312" y="150" width="86" height="56" rx="8" fill="var(--sl-color-gray-6)" stroke="var(--sl-color-gray-5)"/>
    <text x="355" y="174" fill="var(--sl-color-white)" font-weight="600">Queue</text>
    <text x="355" y="192" fill="var(--sl-color-gray-3)">bounded</text>
    <path d="M398 178H405" stroke="var(--sl-color-gray-3)" stroke-width="1.5" fill="none" marker-end="url(#arrow)"/>
    <rect x="408" y="150" width="86" height="56" rx="8" fill="var(--sl-color-gray-6)" stroke="var(--sl-color-gray-5)"/>
    <text x="451" y="174" fill="var(--sl-color-white)" font-weight="600">Batch</text>
    <text x="451" y="192" fill="var(--sl-color-gray-3)">size, linger</text>
    <path d="M494 178H501" stroke="var(--sl-color-gray-3)" stroke-width="1.5" fill="none" marker-end="url(#arrow)"/>
    <rect x="504" y="150" width="96" height="56" rx="8" fill="var(--sl-color-gray-6)" stroke="var(--sl-color-gray-5)"/>
    <text x="552" y="174" fill="var(--sl-color-white)" font-weight="600">Send</text>
    <text x="552" y="192" fill="var(--sl-color-gray-3)">retry, breaker</text>
    <path d="M600 178H607" stroke="var(--sl-color-gray-3)" stroke-width="1.5" fill="none" marker-end="url(#arrow)"/>
    <rect x="610" y="150" width="120" height="56" rx="8" fill="var(--sl-color-accent-low)" stroke="var(--sl-color-accent)"/>
    <text x="670" y="174" fill="var(--sl-color-white)" font-weight="600">Langfuse</text>
    <text x="670" y="192" fill="var(--sl-color-gray-3)">a destination</text>
  </g>
  <g>
    <rect x="24" y="250" width="86" height="56" rx="8" fill="var(--sl-color-gray-6)" stroke="var(--sl-color-gray-5)" opacity="0.8"/>
    <text x="67" y="274" fill="var(--sl-color-white)" font-weight="600">Sample</text>
    <text x="67" y="292" fill="var(--sl-color-gray-3)">rate, budget</text>
    <path d="M110 278H117" stroke="var(--sl-color-gray-3)" stroke-width="1.5" fill="none" marker-end="url(#arrow)"/>
    <rect x="120" y="250" width="96" height="56" rx="8" fill="var(--sl-color-gray-6)" stroke="var(--sl-color-gray-5)" opacity="0.8"/>
    <text x="168" y="274" fill="var(--sl-color-white)" font-weight="600">Transform</text>
    <text x="168" y="292" fill="var(--sl-color-gray-3)">redact, drop</text>
    <path d="M216 278H223" stroke="var(--sl-color-gray-3)" stroke-width="1.5" fill="none" marker-end="url(#arrow)"/>
    <rect x="226" y="250" width="76" height="56" rx="8" fill="var(--sl-color-gray-6)" stroke="var(--sl-color-gray-5)" opacity="0.8"/>
    <text x="264" y="274" fill="var(--sl-color-white)" font-weight="600">Map</text>
    <text x="264" y="292" fill="var(--sl-color-gray-3)">dialect</text>
    <path d="M302 278H309" stroke="var(--sl-color-gray-3)" stroke-width="1.5" fill="none" marker-end="url(#arrow)"/>
    <rect x="312" y="250" width="86" height="56" rx="8" fill="var(--sl-color-gray-6)" stroke="var(--sl-color-gray-5)" opacity="0.8"/>
    <text x="355" y="274" fill="var(--sl-color-white)" font-weight="600">Queue</text>
    <text x="355" y="292" fill="var(--sl-color-gray-3)">bounded</text>
    <path d="M398 278H405" stroke="var(--sl-color-gray-3)" stroke-width="1.5" fill="none" marker-end="url(#arrow)"/>
    <rect x="408" y="250" width="86" height="56" rx="8" fill="var(--sl-color-gray-6)" stroke="var(--sl-color-gray-5)" opacity="0.8"/>
    <text x="451" y="274" fill="var(--sl-color-white)" font-weight="600">Batch</text>
    <text x="451" y="292" fill="var(--sl-color-gray-3)">size, linger</text>
    <path d="M494 278H501" stroke="var(--sl-color-gray-3)" stroke-width="1.5" fill="none" marker-end="url(#arrow)"/>
    <rect x="504" y="250" width="96" height="56" rx="8" fill="var(--sl-color-gray-6)" stroke="var(--sl-color-gray-5)" opacity="0.8"/>
    <text x="552" y="274" fill="var(--sl-color-white)" font-weight="600">Send</text>
    <text x="552" y="292" fill="var(--sl-color-gray-3)">retry, breaker</text>
    <path d="M600 278H607" stroke="var(--sl-color-gray-3)" stroke-width="1.5" fill="none" marker-end="url(#arrow)"/>
    <rect x="610" y="250" width="120" height="56" rx="8" fill="var(--sl-color-accent-low)" stroke="var(--sl-color-accent)"/>
    <text x="670" y="274" fill="var(--sl-color-white)" font-weight="600">Datadog</text>
    <text x="670" y="292" fill="var(--sl-color-gray-3)">another</text>
  </g>
</svg>
<figcaption>One span, two destinations. Everything after routing is done separately for each destination the span's routes name.</figcaption>
</figure>

## 1. Receive

The router listens for [OTLP/HTTP](/docs/reference/receivers/) (protobuf or JSON, any common
compression) on port 4318, OTLP/gRPC on 4317, and gateway JSON logs (LiteLLM, Kong, OpenRouter,
untrace or your own field map) at `POST /ingest/{format}`. Before it decodes a body it checks:

- **who sent it**, if [auth](/docs/guides/auth/) is on: an unknown key is 401, a key outside its
  allowed CIDRs 403, a key over its rate limit 429;
- **how big it is**, as sent and as inflated, against `limits.max_request_bytes` (413);
- **whether there is room** in memory (`limits.memory_bytes`): if not, 429 with `Retry-After`, and
  the exporter sends it again later.

Then it decodes the spans. Attributes starting with `router.` are server-owned: a client's are
removed, and `router.tenant` is set from the authenticated key.

## 2. Normalize

LLM tools describe the same call in different conventions: OpenTelemetry GenAI (old and new),
OpenInference, OpenLLMetry, Langfuse, the Vercel AI SDK, Logfire, Pi. The router reads whichever one
a span uses into a single **normalized view**, `genai.*`: operation, provider, request and response
model, tokens, cost, conversation id, agent and tool names, errors. Routes and samplers read that
view, so one rule such as `model: "gpt-4*"` works for every SDK.

The view is computed only if a condition or sampler needs it, and reading it never changes the span.
The [routing reference](/docs/reference/routing/#the-normalized-view-genai) lists what each
convention maps to.

## 3. Route

[Routes](/docs/reference/routing/) decide where a span goes. Each route has a condition (`when`) and
a list of destinations (`to`):

```yaml
routing:
  mode: all # the default: a span goes to every route it matches
  default: { to: [archive] } # spans no route matched
  routes:
    - { name: everything, when: {}, to: [langfuse] }
    - { name: prod-errors, when: { environment: production, status: error }, to: [slack] }
```

In `mode: all`, a span goes to the union of the destinations of every route it matches; in
`mode: first`, only to the first matching route's. A span no route matches goes to
`routing.default`, or is dropped and counted in `router_spans_unrouted_total`.

From here on, the span is handled once per destination.

## 4. Sample

A route can keep only part of what it matches: a `sample` (by rate, per session, a reservoir of
traces per window, or an adaptive target rate) and a daily cost `budget`. Rate and per-session
sampling are decided from the trace or conversation id, so every replica keeps or drops the same
traces. Spans a sampler drops are counted `sampled_out`; a spent budget counts as `filtered`. See
[Sample spans](/docs/guides/sampling/).

## 5. Transform

The [transforms](/docs/reference/transforms/) named by the routes that sent a span to a destination
are applied to **a copy** for that destination: redact PII patterns, remove attributes, drop prompts
and completions, keep only some attributes, truncate, set, rename, encrypt, or enrich with cost.
Another destination of the same span gets it as it was received. When several routes send one span
to one destination, their transforms merge, and the strictest of each wins.

## 6. Map

A destination's `map` rewrites the span into the dialect that tool reads: `langfuse`,
`openinference` (Phoenix, Arize), `genai_1_37`, `genai_legacy`, or `genai_only`, which keeps only
spans that are part of an LLM call or an agent's work. See [Mappings](/docs/reference/mappings/).

## 7. Deliver

Each destination has its own [delivery](/docs/concepts/delivery/) machinery: a queue bounded in
bytes, a batcher, up to `max_in_flight` concurrent sends that retry with backoff, and a circuit
breaker. A slow or dead destination fills only its own queue. Every span ends in exactly one outcome
of `router_spans_total{destination,outcome}`: `delivered`, or the reason it was not.

## Logs follow the same rules

OTLP log records (`/v1/logs`) are routed by the same `when`, `mode`, `default`, budget and transforms,
but only to destinations with `logs: true`, and samplers do not apply to them. Some tools (Claude
Code, Gemini CLI) put prompts in log records, not spans. See
[Logs to destinations](/docs/reference/receivers/#logs-to-destinations).

## Try it without sending anything

`openspans test --config config.yaml span.json` and the admin endpoint `POST /v1/debug/route` run
this whole pipeline on an OTLP/JSON export and show, for each span, the routes it matched and the
exact span each destination would receive. Nothing is sent.
