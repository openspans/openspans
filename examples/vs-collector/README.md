# The same job in OpenSpans and in the OpenTelemetry Collector

One set of agent spans goes to both, set up to follow the same five rules:

| Tool | What it may have |
|---|---|
| archive | every span, whole |
| evals | every span, with emails and secrets hashed |
| monitoring | production spans, without prompts |
| experiments | 10% of conversations, each kept whole, with emails and secrets hashed |
| slack | one message per failed span, with emails and secrets hashed |

It needs Docker and no accounts: `compare.py` stands in for the tools, sends the spans and prints
what each tool got.

```bash
git clone https://github.com/openspans/openspans && cd openspans/examples/vs-collector
docker compose up --abort-on-container-exit
docker compose down
```

```
tool         router     spans chats whole  still readable
archive      openspans   1900   500   500  email, API key, password, prompt
archive      collector   1900   500   500  email, API key, password, prompt
evals        openspans   1900   500   500  prompt
evals        collector   1900   500   500  prompt
monitoring   openspans    400     0     0  -
monitoring   collector    400     0     0  -
experiments  openspans    207    53    53  prompt
experiments  collector    196    52    52  prompt

openspans to Slack, 100 messages: {"text":"ERROR | execute_tool | 1.00s | connect postgres://app:[URL_PASSWORD:51d9d8401150a98e]@db/orders failed for [EMAIL:a5530ffa2f4d4cea]"}

collector to Slack, 100 messages: {"text": "ERROR | execute_tool query_orders | 1.00s | connect postgres://app0214a51fbd501a0cb94278b1a7381afdb1ca4b8eeb169f4f22f4f8d93f65b094db/orders failed for a5530ffa2f4d4cea1b515ba78ebd123597ce58167b9241b6a8064dbad33854ef"}
```

`still readable` lists what `compare.py` planted and then found in what the tool received. The
archive is meant to hold all of it, and evals and experiments the prompt. `whole` counts the chats
that arrived with all three turns; monitoring gets no chats, because they come from staging. The two
hash a conversation's id differently, so they keep different ones.

To see what the Collector's own sampler does with chats, put `probabilistic_sampler:
{sampling_percentage: 10}` in place of `filter/tenth_of_conversations`: it keeps pieces of 142 chats
and none of them whole.

## What each one takes

Both follow all five rules. This is what that took:

| | OpenSpans | Collector |
|---|---|---|
| Config, without comments and blank lines | 56 lines ([openspans.yaml](openspans.yaml)) | 80 lines ([collector.yaml](collector.yaml)) |
| Code of your own | none | a 19-line relay to Slack ([slack_relay.py](slack_relay.py)) |
| Processes | 1 | 2 |
| Image to pull (linux/amd64, compressed) | 7 MB | 52 MB |

Measured with OpenSpans 1.2.1 and Collector 0.167.0. The Collector is its Kubernetes build, which has
every part this config uses; the contrib build is 116 MB. Both files are written in the same compact
YAML. With one value to a line they are 74 and 102 lines.

What you write yourself in the Collector:

- **What a secret looks like.** One regular expression for each kind. This config has five. OpenSpans'
  `api_key` and `secret` also know AWS, GitHub and Slack keys and bearer tokens.
- **The status message.** The `redaction` processor reads attributes. SDKs put an exception's text in
  the span's status message, which it does not read, so the config moves the message into an
  attribute, redacts it and moves it back.
- **A password that is repeated.** The agent reads `DB_PASSWORD=…` from a file and then repeats the
  password in a sentence. Two statements find it and mark the repeat, for one password to a span.
  OpenSpans hides each secret it finds everywhere else in the span, if it has at least 8 characters
  with a letter and a digit. Neither can hide a password that another span repeats on its own.
- **Each SDK's names.** For the conversation, so that the sample keeps it whole (the samplers go by
  trace id), and for everything that is not a prompt.
- **Slack.** There is no exporter for it. It can be done without code: send each failed span back in
  as a log, and post it with the contrib build's `splunk_hec` exporter and `export_raw`. That config came to 96
  lines.

If you can write a shorter Collector config that prints the same table, open a pull request.

## When to use the Collector

It takes metrics, samples whole traces once they have ended, keeps its queue on disk across a restart
and sends OTLP over gRPC. OpenSpans does none of these. If you need them, keep the Collector and let it
[send your agents' traces on to OpenSpans](../../docs/sources.md#opentelemetry-collector).
