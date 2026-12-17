---
title: Sample spans and cap cost
description: Send a share of traffic to a destination - by rate, whole conversations, a reservoir of traces, an adaptive target, or a daily cost budget.
---

Sampling is **per route**, so one destination can get every span while another gets 10% of them.
Write `sample` (and optionally `budget`) on the route:

```yaml
routing:
  routes:
    - { name: all-to-archive, when: {}, to: [archive] }
    - name: some-to-braintrust
      when: { environment: production }
      sample: { rate: 0.1 }
      to: [braintrust]
```

## Pick a mode

| You want                                      | Write                                                   |
| --------------------------------------------- | ------------------------------------------------------- |
| A fixed share of traces                       | `sample: { rate: 0.1 }`                                 |
| Whole conversations, kept or dropped together | `sample: { mode: per_session, rate: 0.25 }`             |
| At most N traces per window                   | `sample: { mode: reservoir, traces: 1000, window: 1h }` |
| About N spans per second, whatever comes in   | `sample: { mode: adaptive, target_spans_per_sec: 50 }`  |
| A spending cap per day                        | `budget: { cost_usd_per_day: 50 }`                      |

- **`rate`** decides from the trace id, so all spans of a trace are kept or dropped together, on
  every replica and every route alike. A lower rate keeps a subset of a higher one's traces.
- **`per_session`** hashes the conversation id (`genai.conversation_id`, else `session.id`, else
  the trace id), so a whole conversation is kept or dropped.
- **`reservoir`** keeps the first N traces of each window (`window` defaults to 1h); a kept trace
  stays kept.
- **`adaptive`** sets a rate each window (default 10s) from what the route was offered.
- **`budget`** stops the route once the day's cost of what it sent passes N, until 00:00 UTC. The
  cost is the one the span states, else tokens times the built-in
  [price table](/docs/reference/transforms/#the-price-table).

Spans a sampler drops are counted `sampled_out`; spans a spent budget stops are `filtered`.

## A/B splits

`salt` mixes the hash, so routes with different salts sample independently. The same salt with
complementary `offset`s gives disjoint halves:

```yaml
- { name: arm-a, when: {}, sample: { rate: 0.5, salt: exp1 }, to: [tool-a] }
- { name: arm-b, when: {}, sample: { rate: 0.5, salt: exp1, offset: 0.5 }, to: [tool-b] }
```

## Replicas and reloads

- `rate` and `per_session` are stateless: every replica decides the same way.
- `reservoir`, `adaptive` and `budget` keep state **per replica**, in memory: N replicas keep (or
  spend) up to N times the configured amount. Divide the numbers by your replica count.
- Their state resets on every config reload.
- Sampling applies to spans only. Log records that match a route are delivered whatever its
  `sample` says.

Sampling decides per span (`routing.trace_scope: span`); tail sampling on whole traces is not built.
Details and limits are in [Sampling and budgets](/docs/reference/sampling/).
