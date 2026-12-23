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
```

```
tool         router     spans conversations whole  still readable
archive      openspans   1504           500   500  email, API key, password, prompt
archive      collector   1504           500   500  email, API key, password, prompt
evals        openspans   1504           500   500  prompt
evals        collector   1504           500   500  password, prompt
monitoring   openspans      4             0     0  -
monitoring   collector      4             0     0  -
experiments  openspans    165            55    55  -
experiments  collector    189            63    63  -

openspans to Slack: {"text":"ERROR | execute_tool | 1.00s | connect postgres://app:[URL_PASSWORD:51d9d8401150a98e]@db/orders failed for [EMAIL:a5530ffa2f4d4cea]"}

collector to Slack: {"text": "ERROR | execute_tool query_orders | 1.00s | connect postgresa01477d0f24864769d5dd02ad88398ebfb3975e104f5d65b254ce5a526749334db/orders failed for a5530ffa2f4d4cea1b515ba78ebd123597ce58167b9241b6a8064dbad33854ef"}
```

`still readable` lists what `compare.py` planted and then found in what the tool received. The
archive is meant to hold all of it, and evals the prompt. Both keep about 10% of the conversations;
they hash the id differently, so they keep different ones.

## What each one takes

| | OpenSpans 1.2.1 | Collector 0.167.0 (contrib) |
|---|---|---|
| Config, without comments and blank lines | 56 lines ([openspans.yaml](openspans.yaml)) | 109 lines ([collector.yaml](collector.yaml)) |
| Code of your own | none | a relay to Slack ([slack_relay.py](slack_relay.py)) |
| Processes | 1 | 2 |
| Image to pull (linux/amd64, compressed) | 7 MB | 116 MB |

The Collector's config is the best we could write. If you can make it shorter, or make it hide the
password, open a pull request. Four things took the extra lines:

- **The status message.** The `redaction` processor covers attributes. SDKs put an exception's text in
  the span's status message, which it does not read, so the config moves the message into an
  attribute, redacts it and moves it back.
- **The names.** Each SDK has its own name for the prompt, the model and the conversation. The
  `gen_ai_normalizer` processor knows OpenInference, OpenLLMetry and Spring AI; the Vercel AI SDK's
  are listed by hand.
- **Whole conversations.** The samplers go by trace id, and each turn of a chat is often a trace of
  its own. The config hashes the conversation id in a `filter` instead.
- **Slack.** There is no exporter for it.

The password left in `evals` is one the agent read from a file (`DB_PASSWORD=…`, hashed) and then
repeated in a sentence, where no pattern can tell it is a password. OpenSpans hides a secret it has
found everywhere in the same span.

## When to use the Collector

It takes metrics, samples whole traces once they have ended, keeps its queue on disk across a restart
and sends OTLP over gRPC. OpenSpans does none of these. If you need them, keep the Collector and let it
[send your agents' traces on to OpenSpans](../../docs/sources.md#opentelemetry-collector).
