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
      patterns: [email, phone, credit_card, ssn, iban, ip, api_key, jwt, private_key, secret, url_password]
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
`ip`, `api_key` (OpenAI, Anthropic, AWS, GitHub, GitLab, Slack, Google, Stripe, Hugging Face and
other key shapes), `jwt`, `private_key`, `secret`, `url_password` and `home_path`. Add your own as a regex or `{ name, pattern }`, and exempt matches with `allow: [regex]`. The full table is in
[Transforms and redaction](/docs/reference/transforms/#pii-patterns).

:::caution[Patterns are a safety net]
They find what looks like an email or a card number, and miss what is written another way: names,
postal addresses, company names you have not listed, a password told in a sentence. To keep content away from a destination,
drop it.
:::

## Clean up what a coding agent read

Coding agents record what their tools print: `.env` files, connection strings, headers, paths. These
patterns are for that:

```yaml
transforms:
  agent:
    redact:
      patterns:
        - api_key
        - private_key # PEM blocks, cut short or whole
        - secret # DB_PASSWORD=…, "apiKey": "…", --password …, Authorization: …
        - url_password # postgres://app:…@db
        - home_path # /home/…, /Users/…
        - { name: customer, pattern: "(?i)\\b(acme|globex)\\b" } # yours to list
```

`secret`, `url_password` and `home_path` hide the value and keep what is around it, so a trace still
reads:
`DB_PASSWORD=[REDACTED]`, `postgres://app:[REDACTED]@db/app`, `/home/[REDACTED]/app`. `secret` also
hides the whole value of an attribute whose name says what it is, such as `db.password`.

An agent often reads a password and then repeats it: `I'll log in with hunter2x`. Once `secret` or
`url_password` has found a value, it is hidden everywhere else in the same span or log record too, if
it has 8 characters or more with a letter and a digit. Another span that repeats it with nothing to
say what it is still holds it.

Claude Code sends its content as log records: set `logs: true` on the destination, and the same
patterns apply to them.

## Drop prompts and completions

```yaml
transforms:
  no-content:
    redact: { content: drop }
```

This keeps only what is known not to be content: numbers and booleans (tokens, cost, timing),
and the text of known names (model, provider, operation, ids, finish reasons, agent and tool names,
error type, service and host) in every convention OpenSpans reads. Everything else goes from the
span, its events, links and scope, whether or not we have heard of the field: prompts, answers, tool
arguments and results, documents, error messages and stack traces. The status message goes too, and
so do log record bodies on a `logs: true` destination.

Your own string attributes go as well. List the ones the destination needs, by name or glob:

```yaml
transforms:
  no-content:
    redact: { content: drop, keep: [team, app.*] }
```

[Transforms and redaction](/docs/reference/transforms/#what-content-drop-keeps) says what stays. Of a
span's or event's name the first word stays, and the rest only where it is metadata too
(`chat gpt-4o`).

A chat alert still names the error type. Transforms merge per destination and the strictest wins, so
a second route to the same destination cannot bring the error messages back. To send them to an error
tracker, make it a destination of its own.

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
  first: content drops if any drops, `keep` is what all that drop it list, patterns and attributes
  are unioned, `remove` beats `mask` beats `hash`, `include_only` is the intersection.
- Two transforms that hash (or encrypt) with **different keys** for one destination are refused at
  load: pick one key.
- The order inside one transform is fixed: `include_only`, deletions, `rename`, `set`, enrichment,
  pattern redaction, `truncate`, `encrypt`.
