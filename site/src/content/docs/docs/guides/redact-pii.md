---
title: Redact PII and drop prompts
description: Hash, mask or remove emails, phone numbers, card numbers and API keys, drop prompts and completions, or encrypt fields - for one destination, while another keeps the whole span.
---

Redaction in OpenSpans is **per destination**. A transform is applied to the copy of a span going to
the destinations of the route that names it; every other destination gets the span as it was
received. So the internal copy can stay whole while a third-party tool sees hashes or nothing.

## Hash PII for one destination

```yaml
transforms:
  pii:
    redact:
      patterns: [email, phone, credit_card, ssn, iban, ip, api_key, jwt]
      with: hash
      key: ${secret:pii_key}
    user_identity: drop # removes user.* and enduser.*

routing:
  routes:
    - { name: internal, when: {}, to: [archive] } # whole spans
    - { name: vendor, when: {}, transforms: [pii], to: [datadog] } # redacted copy
```

`patterns` looks for matches in **every string** of the span: attributes at any depth, events,
links, scope, resource, the span name, the status message and the trace state. Text inside a JSON
string (a message body) is searched like any string.

`with` picks what replaces a match:

| `with`   | Result                                                                                                              |
| -------- | ------------------------------------------------------------------------------------------------------------------- |
| `mask`   | `[REDACTED]`                                                                                                        |
| `hash`   | `[EMAIL:ab12cd34c6d70877]`: the first 8 bytes of an HMAC-SHA256 under `key`. Stable, so joins and counts still work |
| `remove` | nothing                                                                                                             |

The built-in patterns are `email`, `phone`, `credit_card` (Luhn-checked), `ssn`, `iban` (mod 97),
`ip`, `api_key` (OpenAI, Anthropic, AWS, GitHub, Slack and Google key shapes) and `jwt`. Add your own
as a regex or `{ name, pattern }`, and exempt matches with `allow: [regex]`. The full table is in
[Transforms and redaction](/docs/reference/transforms/#pii-patterns).

:::caution[Patterns are a safety net]
They find what looks like an email or a card number, and miss what is written another way: names,
postal addresses, a card number spelled out in words. To keep content away from a destination,
drop it.
:::

## Drop prompts and completions

```yaml
transforms:
  no-content:
    redact: { content: drop }
```

This removes the content fields of every convention it knows (GenAI, OpenInference, OpenLLMetry,
Langfuse, Vercel AI SDK, Pydantic AI, Logfire, Strands, CrewAI, Claude Code, Gemini CLI) from spans,
their events and log records: messages, instructions, tools' definitions, arguments and results,
retrieved documents. It also removes error text (exception messages and stack traces, the span's
status message), since an error often quotes what failed, and blanks log record bodies on a
`logs: true` destination. Model, token counts, timing, cost, tool names, the status code and the
error type stay, so the destination can still chart usage, latency and errors, and a chat alert
still names the error type. The full list is in the
[transforms reference](/docs/reference/transforms/).

Transforms merge per destination and the strictest wins, so a second route to the same destination
cannot bring the error messages back. To send them to an error tracker, make it a destination of its
own.

It is a denylist: a field it does not know, a new SDK version's or your own, stays. Remove those by
name with `redact.attributes: [my.prompt.*]`. Where content must never leave, keep only what you
list with `include_only`.

## Keep only what you list

```yaml
transforms:
  metrics-only:
    include_only: [gen_ai.request.model, gen_ai.usage.*, gen_ai.operation.name]
```

`include_only` keeps only those attributes on the span, its events, links, scope and resource (the
resource also keeps `service.*` and `router.*`).

## Encrypt fields

```yaml
transforms:
  sealed:
    encrypt:
      fields: [gen_ai.input.messages, gen_ai.output.messages]
      key: ${secret:content_key} # 32 bytes, base64: openssl rand -base64 32
```

Values become `enc:v1:` and the base64 of an AES-256-GCM nonce and ciphertext, so the destination
stores them and only holders of the key can read them.

## Check it before you rely on it

Run a span with real-looking content through `openspans test` and read what each destination
would get:

```bash
openspans test --config config.yaml span.json
```

## Rules worth knowing

- A transform is **idempotent**: applying it twice changes nothing.
- Redaction leaves **no match behind** in any field a destination receives, including the encoded
  body. This is property-tested and has an acceptance scenario.
- When several routes send one span to one destination, their transforms **merge**, strictest
  first: content drops if any drops, patterns and attributes are unioned, `remove` beats `mask`
  beats `hash`, `include_only` is the intersection.
- Two transforms that hash (or encrypt) with **different keys** for one destination are refused at
  load: pick one key.
- The order inside one transform is fixed: `include_only`, deletions, `rename`, `set`, enrichment,
  pattern redaction, `truncate`, `encrypt`.
